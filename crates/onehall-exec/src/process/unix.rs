//! Process-group run domain for macOS and Linux. Best effort only: a child
//! may leave its group or session. Never turn the disappearance of a leader
//! into proof about every descendant.
use super::birth::{birth, Birth};
use onehall_core::tasks::runtime::RunDomain;
use std::{io, sync::Mutex};
use tokio::process::{Child, Command};

#[derive(Default)]
pub struct NativeGroup {
    leaders: Mutex<Vec<Birth>>,
    /// Descendants found (and killed) at cancel time that had left the
    /// group: shells an agent starts in their own session.
    extras: Mutex<Vec<Birth>>,
    sealed: Mutex<bool>,
    /// Where the leaders are written as they start (see `save_leaders`).
    record: Mutex<Option<std::path::PathBuf>>,
}

impl NativeGroup {
    pub fn new() -> io::Result<Self> {
        Ok(Self::default())
    }

    /// A group of leaders recorded by an earlier server process.
    pub fn from_leaders(leaders: Vec<Birth>) -> Self {
        let group = Self::default();
        *group.leaders.lock().unwrap() = leaders;
        group
    }

    /// Keep the leaders of this run on disk at `path` from now on.
    pub fn record_to(&self, path: std::path::PathBuf) {
        *self.record.lock().unwrap() = Some(path);
    }

    fn save_record(&self) {
        if let Some(path) = self.record.lock().unwrap().as_ref() {
            let leaders = self.leaders.lock().unwrap().clone();
            if let Err(e) = super::save_leaders(path, &leaders) {
                tracing::warn!("could not record the run's processes: {e}");
            }
        }
    }

    /// Start `command` as the leader of a new process group of this run.
    pub fn spawn(&self, command: &mut Command) -> io::Result<Child> {
        if *self.sealed.lock().unwrap() {
            return Err(io::Error::other("Run is closing"));
        }
        command.process_group(0).kill_on_drop(true);
        let mut child = command.spawn()?;
        match child.id().and_then(birth) {
            Some(identity) => {
                self.leaders.lock().unwrap().push(identity);
                self.save_record();
                Ok(child)
            }
            None => {
                let _ = child.start_kill();
                Err(io::Error::other("Child birth identity unavailable"))
            }
        }
    }

    /// Kill every group this run started. A stale PID never authorises a
    /// signal to somebody else's group. After this no child can be started.
    pub fn kill_all(&self) -> io::Result<()> {
        *self.sealed.lock().unwrap() = true;
        self.kill_descendants();
        for identity in self.leaders.lock().unwrap().iter() {
            if birth(identity.pid) != Some(*identity) {
                // Gone, or the PID now belongs to someone else. The group of
                // a dead leader may still hold orphans: signal it only while
                // the group still exists AND its id is not a live stranger.
                let pgid = identity.pid as i32;
                if unsafe { libc::kill(-pgid, 0) } == 0 && birth(identity.pid).is_none() {
                    let _ = unsafe { libc::kill(-pgid, libc::SIGKILL) };
                }
                continue;
            }
            let pid = i32::try_from(identity.pid).map_err(|_| io::Error::other("Invalid owned PID"))?;
            if unsafe { libc::getpgid(pid) } != pid {
                continue;
            }
            if unsafe { libc::kill(-pid, libc::SIGKILL) } != 0 {
                let err = io::Error::last_os_error();
                if err.raw_os_error() != Some(libc::ESRCH) {
                    return Err(err);
                }
            }
        }
        Ok(())
    }

    /// Walk the process tree below every live leader and kill what it finds,
    /// including processes that left the group (an agent's shell usually runs
    /// in its own session). Each is remembered by its birth identity so a
    /// reused PID is never signalled and never mistaken for ours. Children
    /// that were already reparented to init before this call are not found.
    fn kill_descendants(&self) {
        let roots: Vec<u32> = self
            .leaders
            .lock()
            .unwrap()
            .iter()
            .filter(|l| birth(l.pid) == Some(**l))
            .map(|l| l.pid)
            .collect();
        if roots.is_empty() {
            return;
        }
        let found = descendants(&roots);
        let mut extras = self.extras.lock().unwrap();
        for pid in found {
            if let Some(identity) = birth(pid) {
                if !extras.contains(&identity) {
                    extras.push(identity);
                }
            }
        }
        for identity in extras.iter() {
            if birth(identity.pid) == Some(*identity) {
                let _ = unsafe { libc::kill(identity.pid as i32, libc::SIGKILL) };
            }
        }
    }

    /// Whether any process still sits in one of this run's groups, or is one
    /// of the descendants found at cancel time.
    pub fn any_alive(&self) -> bool {
        if self.extras.lock().unwrap().iter().any(|e| birth(e.pid) == Some(*e)) {
            return true;
        }
        self.leaders.lock().unwrap().iter().any(|l| {
            let pgid = l.pid as i32;
            // `kill(-pgid, 0)` succeeds while the group has any member
            // (zombies included); EPERM means a member exists too.
            let r = unsafe { libc::kill(-pgid, 0) };
            r == 0 || io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
        })
    }

    pub fn leader_count(&self) -> usize {
        self.leaders.lock().unwrap().len()
    }

    /// How many leaders are no longer alive.
    pub fn leaders_gone(&self) -> usize {
        self.leaders.lock().unwrap().iter().filter(|l| birth(l.pid) != Some(**l)).count()
    }

    #[cfg(test)]
    pub(crate) fn push_leader(&self, b: Birth) {
        self.leaders.lock().unwrap().push(b);
    }
}

impl RunDomain for NativeGroup {
    fn cancel(&self) -> io::Result<()> {
        self.kill_all()
    }
    fn populated(&self) -> io::Result<bool> {
        Ok(self.any_alive())
    }
}

impl Drop for NativeGroup {
    fn drop(&mut self) {
        let _ = self.kill_all();
    }
}

/// `(pid, parent)` of every process, from `ps` (the same on macOS and Linux).
fn process_table() -> Vec<(u32, u32)> {
    let Ok(out) = std::process::Command::new("ps").args(["-axo", "pid=,ppid="]).output() else {
        return Vec::new();
    };
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|line| {
            let mut it = line.split_whitespace();
            Some((it.next()?.parse().ok()?, it.next()?.parse().ok()?))
        })
        .collect()
}

/// Every transitive child of `roots` (the roots themselves excluded).
fn descendants(roots: &[u32]) -> Vec<u32> {
    let table = process_table();
    let mut found: Vec<u32> = Vec::new();
    let mut frontier: Vec<u32> = roots.to_vec();
    while let Some(parent) = frontier.pop() {
        for (pid, ppid) in &table {
            if *ppid == parent && !found.contains(pid) && !roots.contains(pid) {
                found.push(*pid);
                frontier.push(*pid);
            }
        }
    }
    found
}
