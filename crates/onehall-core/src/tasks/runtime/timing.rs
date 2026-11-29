//! One log line per stage of a run, with elapsed milliseconds since the run
//! was first seen (queued) and since the stage before. When a new task is slow
//! the log says where the time went.
//!
//! Stages in order: queued, claimed, adapter_spawned, session_created,
//! prompt_sent, first_output, done. Each is logged once per task.
use std::{
    collections::HashMap,
    sync::{Mutex, OnceLock},
    time::Instant,
};

struct Clock {
    start: Instant,
    last: Instant,
    seen: Vec<String>,
}

fn clocks() -> &'static Mutex<HashMap<String, Clock>> {
    static CLOCKS: OnceLock<Mutex<HashMap<String, Clock>>> = OnceLock::new();
    CLOCKS.get_or_init(Mutex::default)
}

tokio::task_local! {
    static CURRENT: String;
}

/// Runs `future` with `key` as the task that [`mark_current`] reports for.
pub async fn scope<F: std::future::Future>(key: String, future: F) -> F::Output {
    CURRENT.scope(key, future).await
}

/// Marks a stage of the task the surrounding [`scope`] belongs to; nothing
/// happens outside one.
pub fn mark_current(stage: &str) {
    let _ = CURRENT.try_with(|key| mark(key, stage));
}

/// Marks `stage` for `key` (a task id). Only the first mark of a stage counts.
/// Returns the line that was logged, which is what the tests look at.
pub fn mark(key: &str, stage: &str) -> Option<String> {
    let now = Instant::now();
    let mut all = clocks().lock().unwrap();
    if all.len() > 2000 && !all.contains_key(key) {
        // Tasks that never finished must not pile up.
        all.clear();
    }
    let clock = all.entry(key.to_owned()).or_insert_with(|| Clock { start: now, last: now, seen: Vec::new() });
    if clock.seen.iter().any(|s| s == stage) {
        return None;
    }
    clock.seen.push(stage.to_owned());
    let total = now.duration_since(clock.start).as_millis();
    let step = now.duration_since(clock.last).as_millis();
    clock.last = now;
    if stage == "done" {
        all.remove(key);
    }
    tracing::info!(task = key, stage, elapsed_ms = total as u64, step_ms = step as u64, "run stage");
    Some(format!("task={key} stage={stage} elapsed_ms={total} step_ms={step}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_stage_is_logged_once_and_done_forgets_the_task() {
        let key = uuid::Uuid::new_v4().to_string();
        assert!(mark(&key, "queued").unwrap().contains("stage=queued elapsed_ms=0"));
        assert!(mark(&key, "queued").is_none());
        assert!(mark(&key, "claimed").is_some());
        assert!(mark(&key, "done").is_some());
        assert!(!clocks().lock().unwrap().contains_key(&key));
    }

    #[tokio::test]
    async fn a_scope_names_the_task_for_code_that_does_not_know_it() {
        let key = uuid::Uuid::new_v4().to_string();
        mark(&key, "queued");
        scope(key.clone(), async { mark_current("adapter_spawned") }).await;
        assert!(clocks().lock().unwrap().get(&key).unwrap().seen.contains(&"adapter_spawned".to_owned()));
        mark(&key, "done");
        mark_current("adapter_spawned");
    }
}
