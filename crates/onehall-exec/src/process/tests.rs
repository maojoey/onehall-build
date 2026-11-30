#![cfg(unix)]
use super::*;
use onehall_core::tasks::runtime::RunDomain;
use std::{process::Stdio, time::Duration};
use tokio::io::{AsyncBufReadExt, BufReader};

#[tokio::test]
async fn isolation_group_kill_stops_the_whole_tree_and_spares_others() {
    let group = NativeGroup::new().unwrap();
    let mut control = tokio::process::Command::new("/bin/sleep")
        .arg("30")
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut cmd = tokio::process::Command::new("/bin/sh");
    cmd.args(["-c", "sleep 30 & echo $!; wait"]).stdout(Stdio::piped());
    let mut child = group.spawn(&mut cmd).unwrap();
    let pid = child.id().unwrap();
    let mut reader = BufReader::new(child.stdout.take().unwrap());
    let mut line = String::new();
    tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line)).await.unwrap().unwrap();
    let descendant: i32 = line.trim().parse().unwrap();
    assert_eq!(unsafe { libc::getpgid(pid as i32) }, pid as i32);
    assert_eq!(unsafe { libc::getpgid(descendant) }, pid as i32);
    assert!(group.populated().unwrap());
    group.cancel().unwrap();
    tokio::time::timeout(Duration::from_secs(5), child.wait()).await.unwrap().unwrap();
    // The signal reaches the descendant a moment after the leader is reaped.
    for _ in 0..100 {
        if !group.any_alive() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(!group.any_alive(), "the descendant must be gone with its leader");
    assert!(control.try_wait().unwrap().is_none(), "an unrelated process survives");
    control.kill().await.unwrap();
}

#[tokio::test]
async fn isolation_stale_birth_does_not_signal_an_unrelated_group() {
    let group = NativeGroup::new().unwrap();
    let mut cmd = tokio::process::Command::new("/bin/sleep");
    cmd.arg("30").process_group(0).kill_on_drop(true);
    let mut child = cmd.spawn().unwrap();
    let mut wrong = birth(child.id().unwrap()).unwrap();
    wrong.start += 1;
    group.push_leader(wrong);
    group.cancel().unwrap();
    assert!(child.try_wait().unwrap().is_none());
    child.kill().await.unwrap();
}

#[tokio::test]
async fn isolation_a_sealed_group_refuses_new_children() {
    let group = NativeGroup::new().unwrap();
    group.cancel().unwrap();
    let mut cmd = tokio::process::Command::new("/bin/sleep");
    cmd.arg("1");
    assert!(group.spawn(&mut cmd).is_err());
}

#[tokio::test]
async fn isolation_dropping_the_group_kills_it() {
    let group = NativeGroup::new().unwrap();
    let mut cmd = tokio::process::Command::new("/bin/sleep");
    cmd.arg("30");
    let mut child = group.spawn(&mut cmd).unwrap();
    drop(group);
    let status = tokio::time::timeout(Duration::from_secs(5), child.wait()).await.unwrap().unwrap();
    assert!(!status.success(), "killed by the group, not a normal exit");
}

#[tokio::test]
async fn isolation_a_descendant_that_left_the_group_is_killed_and_still_counted() {
    // `setsid` puts the sleeper in a session and group of its own, as an
    // agent's shell tool does.
    let group = NativeGroup::new().unwrap();
    let mut cmd = tokio::process::Command::new("/bin/sh");
    cmd.args(["-c", "perl -e 'use POSIX; POSIX::setsid(); exec q(/bin/sleep), q(31)' & echo $!; wait"]).stdout(Stdio::piped());
    let mut child = group.spawn(&mut cmd).unwrap();
    let mut reader = BufReader::new(child.stdout.take().unwrap());
    let mut line = String::new();
    tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line)).await.unwrap().unwrap();
    let escaped: i32 = line.trim().parse().unwrap();
    // Poll: under load the perl start-up can take well over a fixed pause.
    let leader = child.id().unwrap() as i32;
    let mut left = false;
    for _ in 0..100 {
        let pg = unsafe { libc::getpgid(escaped) };
        if pg != -1 && pg != unsafe { libc::getpgid(leader) } {
            left = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(left, "it left the group");
    group.cancel().unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(5), child.wait()).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!group.any_alive(), "the escaped descendant must be gone too");
    assert_eq!(unsafe { libc::kill(escaped, 0) }, -1, "the sleeper is dead");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn leaders_written_down_let_a_new_server_stop_what_an_old_one_left() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("run-processes").join("r1.leaders");
    let group = NativeGroup::new().unwrap();
    group.record_to(path.clone());
    let mut cmd = tokio::process::Command::new("/bin/sh");
    cmd.args(["-c", "sleep 30 & wait"]);
    let mut child = group.spawn(&mut cmd).unwrap();
    let pid = child.id().unwrap();
    let leaders = load_leaders(&path).expect("the leader is on disk as soon as it starts");
    assert_eq!(leaders.len(), 1);
    assert_eq!(leaders[0].pid, pid);
    assert_eq!(Some(leaders[0]), birth(pid));
    // The old server is "gone"; the run's processes are not. A new one reads the record.
    assert!(group.any_alive());
    // (Here the old leader is still our child; something has to reap it, as init would.)
    let reaper = tokio::spawn(async move { child.wait().await });
    assert!(tokio::task::spawn_blocking(move || recover_leaders(&leaders)).await.unwrap());
    tokio::time::timeout(Duration::from_secs(5), reaper).await.unwrap().unwrap().unwrap();
    assert!(!group.any_alive(), "the leader and its sleeping child are both gone");
}

#[tokio::test]
async fn recovery_never_touches_a_process_that_only_reuses_a_recorded_pid() {
    let mut stranger = tokio::process::Command::new("/bin/sleep").arg("30").kill_on_drop(true).spawn().unwrap();
    let mut wrong = birth(stranger.id().unwrap()).unwrap();
    wrong.start += 1;
    // The record says "pid P started at T"; P now has another start time.
    assert!(recover_leaders(&[wrong]), "the recorded leader is gone");
    assert!(stranger.try_wait().unwrap().is_none(), "the stranger was not signalled");
    stranger.kill().await.unwrap();
}

#[test]
fn a_broken_record_is_no_record() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("x.leaders");
    assert!(load_leaders(&path).is_none());
    std::fs::write(&path, "12 nope 0\n").unwrap();
    assert!(load_leaders(&path).is_none());
    save_leaders(&path, &[Birth { pid: 7, start: 9, fraction: 1 }]).unwrap();
    assert_eq!(load_leaders(&path), Some(vec![Birth { pid: 7, start: 9, fraction: 1 }]));
}
