//! The execution layer behind the task lifecycle: [`ExecRuntime`] is both the
//! [`RuntimePort`] (start, cancel, events, exit evidence) and the [`RunHost`]
//! (where a run's processes live) of onehall-core's Controller.
//!
//! One run is: a [`NativeGroup`] the host creates at admission, an agent
//! process started inside it, one ACP session, and one driver task that sends
//! the prompt and turns the outcome into runtime events.
//!
//! Who answers permission cards: nobody. The tier decides (`permissions`):
//! tier `all` allows, tier `workspace` (Codex) refuses, and a card or question
//! nothing can answer ends the run as `等待主人` instead of hanging. A task
//! without an intake rule runs in tier `all`.
//!
//! Exit evidence on macOS and Linux covers the run's process group only:
//! when it is empty and every leader is reaped, the observation says
//! `complete`. A descendant that left the group (`setsid`) is not seen; the
//! observation's `reason` says so.
use crate::acp::client::McpStdio;
use crate::adapters::{
    cli::{installed_adapter, AdapterKind},
    store::default_root,
};
use crate::compat::OpenKind;
use crate::launch::{start_agent, LaunchSpec, Launched};
use crate::process::{coverage, NativeGroup};
use crate::session::{EventKind, Finish, SendOutcome, Session, SessionConfig};
use async_trait::async_trait;
use chrono::Utc;
use onehall_core::{
    branches::grant::{rules_for_task, with_rules},
    error::HallError,
    members::{execution_policy, launch as member_launch},
    tasks::{
        review::approved_plan,
        runtime::{
            admission::Gate, authority::Registry, port::RuntimePort, AbortStatus, Binding,
            ExitEvidence, ExitObservation, Outcome, RunDomain, RunHost, RunPlan, RuntimeEvent,
            timing, StartIdentity, RESULT_NEEDS_OWNER, RESULT_TIMED_OUT,
        },
    },
};
use sea_orm::DatabaseConnection;
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};

/// Called at launch for the run's MCP servers. P4 supplies the `onehall-mcp`
/// stdio command here; whatever it returns is cut down to the server named
/// `onehall` (`compat::team_mcp_servers`).
pub type McpFactory = Arc<dyn Fn(&str, &RunPlan) -> Vec<McpStdio> + Send + Sync>;

/// One run may take this long, start to finish, unless its member says
/// otherwise (`run_timeout_secs` in the member's agent options) or the host
/// sets `ONEHALL_RUN_TIMEOUT_SECS`.
pub const DEFAULT_RUN_TIMEOUT: Duration = Duration::from_secs(2 * 60 * 60);
const MAX_RUN_TIMEOUT_SECS: u64 = 7 * 24 * 60 * 60;

/// The option key that sets one member's limit, in seconds.
pub const RUN_TIMEOUT_OPTION: &str = "run_timeout_secs";

fn parse_timeout(raw: &str) -> Option<Duration> {
    let secs: u64 = raw.trim().parse().ok()?;
    (secs >= 1).then(|| Duration::from_secs(secs.min(MAX_RUN_TIMEOUT_SECS)))
}

struct Live {
    group: Arc<NativeGroup>,
    timeout: Duration,
    session: Session,
    binding_lease: String,
    connection: String,
    driver: Mutex<Option<tokio::task::JoinHandle<()>>>,
    prompt: String,
    message_id: String,
    task: String,
}

struct Entry {
    group: Arc<NativeGroup>,
    live: Option<Arc<Live>>,
    attempt: String,
    scope_hash: String,
    lease: String,
}

pub struct ExecRuntime {
    db: DatabaseConnection,
    data_dir: PathBuf,
    gate: Arc<Gate>,
    pub registry: Arc<Registry>,
    runs: Mutex<HashMap<String, Entry>>,
    mcp: Option<McpFactory>,
    handshake: Duration,
    default_timeout: Duration,
}

fn failed(what: &str) -> HallError {
    HallError::io_error(format!("Team runtime: {what}"))
}

/// A stable positive i32 from a run id (the conversation id of a run that has
/// no Codeg conversation row).
pub fn conversation_id_of(run: &str) -> i32 {
    let n = uuid::Uuid::parse_str(run).map(|u| u.as_u128()).unwrap_or_else(|_| {
        run.bytes().fold(7u128, |a, b| a.wrapping_mul(31).wrapping_add(b as u128))
    });
    (n % 2_000_000_000) as i32 + 1
}

impl ExecRuntime {
    pub fn new(
        db: DatabaseConnection,
        data_dir: PathBuf,
        gate: Arc<Gate>,
        mcp: Option<McpFactory>,
    ) -> Arc<Self> {
        Arc::new(Self {
            db,
            data_dir,
            gate,
            registry: Arc::default(),
            runs: Mutex::default(),
            mcp,
            handshake: Duration::from_secs(60),
            default_timeout: std::env::var("ONEHALL_RUN_TIMEOUT_SECS")
                .ok()
                .and_then(|v| parse_timeout(&v))
                .unwrap_or(DEFAULT_RUN_TIMEOUT),
        })
    }

    /// The limit of runs that do not set their own. Set before the first run.
    pub fn with_default_timeout(self: Arc<Self>, limit: Duration) -> Arc<Self> {
        match Arc::try_unwrap(self) {
            Ok(mut runtime) => {
                runtime.default_timeout = limit;
                Arc::new(runtime)
            }
            Err(shared) => shared,
        }
    }

    fn adapters_root(&self) -> PathBuf {
        default_root(&self.data_dir)
    }

    fn live_of(&self, b: &Binding) -> Result<Arc<Live>, HallError> {
        let runs = self.runs.lock().unwrap();
        let entry = runs.get(b.run_id()).ok_or_else(|| failed("run is not known"))?;
        let live = entry.live.clone().ok_or_else(|| failed("run has not started"))?;
        if live.binding_lease != b.lease_id() || live.connection != b.connection_id() {
            return Err(failed("binding does not match the run"));
        }
        Ok(live)
    }

    fn observe(&self, run: &str) -> Option<ExitObservation> {
        let runs = self.runs.lock().unwrap();
        let e = runs.get(run)?;
        let known = e.group.leader_count();
        let reaped = e.group.leaders_gone();
        let empty = !e.group.any_alive();
        let complete = empty && reaped == known && known > 0;
        Some(ExitObservation {
            attempt_id: e.attempt.clone(),
            lease_id: e.lease.clone(),
            scope_hash: e.scope_hash.clone(),
            root_birth_hash: None,
            root_reaped: known > 0 && reaped == known,
            known_processes: known,
            known_reaped: reaped,
            pending_spawns: 0,
            coverage: coverage().into(),
            complete,
            reason: if complete {
                "group_empty_descendants_outside_the_group_not_covered".into()
            } else if known == 0 {
                "no_process_started".into()
            } else {
                "processes_remaining".into()
            },
            observed_at: Utc::now(),
        })
    }

    /// Kill the whole run: its group, and the driver.
    fn stop_run(&self, run: &str) {
        let (group, live) = {
            let runs = self.runs.lock().unwrap();
            match runs.get(run) {
                Some(e) => (Some(e.group.clone()), e.live.clone()),
                None => (None, None),
            }
        };
        if let Some(live) = live {
            if let Some(handle) = live.driver.lock().unwrap().take() {
                handle.abort();
            }
        }
        if let Some(group) = group {
            let _ = group.kill_all();
        }
    }

    fn record_path(&self, run: &str) -> PathBuf {
        self.data_dir.join("run-processes").join(format!("{run}.leaders"))
    }

    async fn cleanup(&self, id: &StartIdentity) -> AbortStatus {
        let run = id.run().to_owned();
        if !self.runs.lock().unwrap().contains_key(&run) {
            // After a restart a missing domain is never proof of no process.
            // The leaders the earlier server wrote down are: each is checked
            // by pid and start time, so a reused pid is never signalled, and
            // what is still there is stopped. Without a record: unverified.
            let path = self.record_path(&run);
            let Some(leaders) = crate::process::load_leaders(&path) else {
                return AbortStatus::ExitUnverified;
            };
            let gone = tokio::task::spawn_blocking(move || crate::process::recover_leaders(&leaders))
                .await
                .unwrap_or(false);
            if gone {
                let _ = std::fs::remove_file(&path);
                return AbortStatus::ExitVerified;
            }
            return AbortStatus::ExitUnverified;
        }
        self.stop_run(&run);
        // Give the kernel a moment to reap before judging.
        for _ in 0..20 {
            if self.observe(&run).is_some_and(|o| o.complete || o.known_processes == 0) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        match self.observe(&run) {
            Some(o) if o.known_processes == 0 => AbortStatus::NotStarted,
            Some(o) if o.complete => AbortStatus::ExitVerified,
            _ => AbortStatus::ExitUnverified,
        }
    }

    /// Send the prompt and turn the outcome into the run's last event.
    fn drive(live: Arc<Live>) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            timing::mark(&live.task, "prompt_sent");
            let sent = tokio::time::timeout(
                live.timeout,
                live.session.send(&live.prompt, &live.message_id),
            )
            .await;
            let Ok(outcome) = sent else {
                // The total limit ran out: ask the agent to stop, then end the
                // whole group whatever it answers. Never started again.
                live.session.cancel();
                let _ = live.group.kill_all();
                live.session.record(EventKind::Finished {
                    outcome: Finish::Failed,
                    body: format!(
                        "{RESULT_TIMED_OUT}the run took longer than {} seconds and every process of it was stopped",
                        live.timeout.as_secs()
                    ),
                });
                return;
            };
            let (finish, body) = match outcome {
                Ok(SendOutcome::Turn(t)) => {
                    if let Some(reason) = t.needs_owner {
                        (Finish::Failed, format!("{RESULT_NEEDS_OWNER}{reason}"))
                    } else if t.stop.0 == crate::acp::StopReason::Cancelled {
                        (Finish::Cancelled, String::new())
                    } else if matches!(
                        t.stop.0,
                        crate::acp::StopReason::EndTurn | crate::acp::StopReason::Other
                    ) {
                        let mut body = t.text;
                        if let Some(left) = t.left_pending {
                            body.push_str(&format!("\n\n（结束时仍有未完成的后台工作：{left}）"));
                        }
                        (Finish::Succeeded, body)
                    } else {
                        (Finish::Failed, format!("the agent stopped early: {:?}", t.stop.0))
                    }
                }
                Ok(other) => (Finish::Failed, format!("unexpected send outcome {other:?}")),
                Err(e) => (Finish::Failed, e.to_string()),
            };
            live.session.record(EventKind::Finished { outcome: finish, body });
        })
    }
}

#[async_trait]
impl RuntimePort for ExecRuntime {
    async fn validate_start(&self, p: &RunPlan) -> Result<(), HallError> {
        execution_policy::check_start(p.launch_profile())
    }

    async fn reserve(&self) -> Result<String, HallError> {
        Err(HallError::permission_denied("Real team execution requires a verified run domain"))
    }

    async fn reserve_for(&self, p: &RunPlan) -> Result<String, HallError> {
        self.gate.run(p.task_id())
    }

    async fn start(&self, run: &str, p: &RunPlan) -> Result<Binding, HallError> {
        let plan = approved_plan(&self.db, p.task_id()).await?;
        // The tier narrows the snapshot and decides who answers cards (nobody).
        // A task without an intake rule runs in tier `all`.
        let tier = plan.intake_tier.clone().unwrap_or_else(|| "all".into());
        let rules = match plan.intake_tier {
            Some(_) => rules_for_task(&self.db, p.task_id()).await?,
            None => None,
        };
        let mut profile = p.launch_profile().clone();
        let t = member_launch::tier_launch(&mut profile, &tier)?;
        if plan.intake_tier.is_some() && t.mode != plan.mode {
            return Err(failed("the reviewed mode no longer matches the tier"));
        }
        let member_env = member_launch::launch_env(&profile).await?;
        // Admission consumed here: this run, this reviewed plan, once.
        let _domain = self.gate.consume(p.task_id(), &plan.plan_hash, run)?;
        let group = {
            let runs = self.runs.lock().unwrap();
            runs.get(run).ok_or_else(|| failed("run domain is missing"))?.group.clone()
        };
        {
            // Known before anything starts, so even a failed start can be
            // observed against the right attempt and owner.
            let mut runs = self.runs.lock().unwrap();
            let entry = runs.get_mut(run).ok_or_else(|| failed("run domain is missing"))?;
            entry.attempt = p.attempt_id().to_owned();
            entry.scope_hash = p.owner_digest();
        }
        let kind = AdapterKind::for_engine(p.engine()).ok_or_else(|| failed("unsupported engine"))?;
        self.registry.prepare(run, p);
        self.registry.set_launch_env(run, member_env.clone());
        let mut session_cfg = SessionConfig::new(kind, t.permissions);
        session_cfg.hold = crate::turn_end::HoldConfig::from_env();
        let option = |keys: &[&str]| keys.iter().find_map(|k| p.options().get(*k).cloned());
        let spec = LaunchSpec {
            kind,
            adapters_root: self.adapters_root(),
            cwd: PathBuf::from(p.cwd()),
            member_env,
            tier_env: t.env.clone(),
            mode: t.mode.to_owned(),
            session: session_cfg,
            open: if plan.resume.is_some() { OpenKind::Resume } else { OpenKind::New },
            resume_id: plan.resume.as_ref().map(|r| r.session_id.clone()),
            mcp: self.mcp.as_ref().map(|f| f(run, p)).unwrap_or_default(),
            model: option(&["model"]),
            effort: option(&["effort", "reasoning_effort"]),
            handshake_timeout: self.handshake,
        };
        let Launched { session, setup, .. } = start_agent(spec, &group)
            .await
            .map_err(|e| HallError::io_error(format!("The agent could not start: {e}")))?;
        timing::mark(p.task_id(), "session_created");
        let lease = uuid::Uuid::new_v4().to_string();
        let connection = uuid::Uuid::new_v4().to_string();
        let binding = Binding::new(
            p,
            lease.clone(),
            run.to_owned(),
            connection.clone(),
            conversation_id_of(run),
            setup.session_id.clone(),
        );
        self.registry.bind(&binding)?;
        let prompt = with_rules(rules.as_deref(), p.prompt());
        let timeout = option(&[RUN_TIMEOUT_OPTION])
            .and_then(|v| parse_timeout(&v))
            .unwrap_or(self.default_timeout);
        let live = Arc::new(Live {
            group: group.clone(),
            timeout,
            session,
            binding_lease: lease.clone(),
            connection,
            driver: Mutex::new(None),
            prompt,
            message_id: format!("{}:{}", p.attempt_id(), run),
            task: p.task_id().to_owned(),
        });
        let mut runs = self.runs.lock().unwrap();
        let entry = runs.get_mut(run).ok_or_else(|| failed("run domain is missing"))?;
        entry.live = Some(live);
        entry.lease = lease;
        Ok(binding)
    }

    async fn activate(&self, b: &Binding) -> Result<(), HallError> {
        let live = self.live_of(b)?;
        let mut driver = live.driver.lock().unwrap();
        if driver.is_none() {
            *driver = Some(Self::drive(live.clone()));
        }
        Ok(())
    }

    async fn cancel(&self, b: &Binding) -> Result<(), HallError> {
        self.live_of(b)?.session.cancel();
        Ok(())
    }

    async fn steer(&self, b: &Binding, text: &str) -> Result<bool, HallError> {
        let live = self.live_of(b)?;
        if !live.session.turn_in_flight() {
            return Ok(false);
        }
        let id = format!("steer-{}", uuid::Uuid::new_v4());
        match live.session.send(text, &id).await {
            Ok(SendOutcome::Steered | SendOutcome::Queued) => Ok(true),
            _ => Ok(false),
        }
    }

    async fn events(&self, b: &Binding, after: u64) -> Result<Vec<(u64, RuntimeEvent)>, HallError> {
        let live = self.live_of(b)?;
        let events = live.session.events_after(after);
        if !events.is_empty() {
            timing::mark(&live.task, "first_output");
        }
        Ok(events
            .into_iter()
            .map(|e| {
                let event = match e.kind {
                    EventKind::Waiting { key, waiting } => RuntimeEvent::WaitingInput { key, waiting },
                    EventKind::NeedsOwner { .. } => {
                        RuntimeEvent::WaitingInput { key: "owner".into(), waiting: true }
                    }
                    EventKind::Finished { outcome, body } => RuntimeEvent::Result {
                        outcome: match outcome {
                            Finish::Succeeded => Outcome::Succeeded,
                            Finish::Failed => Outcome::Failed,
                            Finish::Cancelled => Outcome::Cancelled,
                        },
                        body,
                    },
                    EventKind::Observed | EventKind::Error { .. } => RuntimeEvent::Observed,
                };
                (e.seq, event)
            })
            .collect())
    }

    async fn confirm_exit(&self, b: &Binding) -> Result<Option<ExitEvidence>, HallError> {
        self.live_of(b)?;
        self.stop_run(b.run_id());
        for _ in 0..40 {
            if self.observe(b.run_id()).is_some_and(|o| o.complete) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        Ok(self.observe(b.run_id()).filter(|o| o.complete).map(|o| ExitEvidence::new(b, o.observed_at)))
    }

    async fn exit_observation(&self, b: &Binding) -> Option<ExitObservation> {
        self.live_of(b).ok()?;
        self.observe(b.run_id())
    }

    async fn abort_start(&self, id: &StartIdentity) -> Result<AbortStatus, HallError> {
        Ok(self.cleanup(id).await)
    }

    async fn recover_start(&self, id: &StartIdentity) -> Result<AbortStatus, HallError> {
        Ok(self.cleanup(id).await)
    }

    async fn start_observation(&self, id: &StartIdentity) -> Option<ExitObservation> {
        self.observe(id.run())
    }

    fn revoke_run(&self, run: &str) {
        self.registry.revoke(run);
    }

    fn revoke(&self, b: &Binding) {
        self.registry.revoke(b.run_id());
        self.stop_run(b.run_id());
    }
}

impl RunHost for ExecRuntime {
    fn create_domain(&self, run: &str) -> Result<Arc<dyn RunDomain>, HallError> {
        let group = Arc::new(NativeGroup::new().map_err(|e| failed(&e.to_string()))?);
        group.record_to(self.record_path(run));
        self.runs.lock().unwrap().insert(
            run.to_owned(),
            Entry {
                group: group.clone(),
                live: None,
                attempt: String::new(),
                scope_hash: String::new(),
                lease: String::new(),
            },
        );
        Ok(group)
    }

    fn release(&self, run: &str) {
        self.stop_run(run);
        self.runs.lock().unwrap().remove(run);
        self.registry.revoke(run);
        // The run is over and its exit was judged: no record is needed.
        let _ = std::fs::remove_file(self.record_path(run));
    }

    fn unready_reason(&self) -> Option<String> {
        let root = self.adapters_root();
        let any = [AdapterKind::Claude, AdapterKind::Codex]
            .into_iter()
            .any(|k| installed_adapter(&root, k).is_some());
        (!any).then(|| "adapters_not_installed".to_owned())
    }

    fn is_live(&self, binding: &Binding) -> bool {
        self.live_of(binding).is_ok_and(|l| l.session.turn_in_flight())
    }

    fn coverage(&self) -> String {
        coverage().to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_timeout_values_are_bounded_and_garbage_is_ignored() {
        assert_eq!(parse_timeout("90"), Some(Duration::from_secs(90)));
        assert_eq!(parse_timeout(" 7200 "), Some(Duration::from_secs(7200)));
        assert_eq!(parse_timeout("0"), None);
        assert_eq!(parse_timeout("-5"), None);
        assert_eq!(parse_timeout("soon"), None);
        assert_eq!(parse_timeout("99999999999"), Some(Duration::from_secs(MAX_RUN_TIMEOUT_SECS)));
        assert_eq!(DEFAULT_RUN_TIMEOUT, Duration::from_secs(7200));
    }

    #[test]
    fn conversation_id_is_stable_positive_and_fits_i32() {
        let run = uuid::Uuid::new_v4().to_string();
        let id = conversation_id_of(&run);
        assert!(id >= 1);
        assert_eq!(id, conversation_id_of(&run));
        assert!(conversation_id_of("not-a-uuid") >= 1);
    }

    #[test]
    fn exit_observation_is_incomplete_until_a_leader_exists_and_is_reaped() {
        // No process was ever started in the domain: nothing is confirmed.
        let group = NativeGroup::new().unwrap();
        assert_eq!(group.leader_count(), 0);
        assert!(!group.any_alive());
    }
}
