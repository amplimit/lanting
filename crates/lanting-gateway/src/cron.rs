//! Cron scheduler — gateway side.
//!
//! Every 60 seconds the scheduler asks the DB for jobs whose `next_run_at`
//! has elapsed, optionally runs each job's `wake_check` script
//! gateway-side (NOT in the agent — fail-open with concurrency cap), then
//! sends a `CronTick` frame to the corresponding agent. Output capture and
//! `[SILENT]` suppression happen on the way back via [`CronScheduler::record_result`],
//! invoked by the agent socket handler when an `AgentToGateway::CronResult`
//! frame arrives. Each tick carries a gateway-assigned `run_id`; a result is
//! accepted only for a run that is still pending, once.
//!
//! The jobs of an agent whose policy has `can_schedule_cron` off are held
//! (issue #548): none is sent while it is off, and nothing of the jobs
//! themselves says so, so they go on once it is on. Recurring ones move on
//! to their next time as they come due; a one-shot stays due, and runs once
//! then.
//!
//! Per-tick state is in-memory; long-lived state lives in `cron_jobs`
//! (next_run_at, enabled) and `cron_runs` (history). Restarting the
//! gateway resumes from whatever the DB says without losing schedule
//! drift.

#![allow(
    clippy::doc_markdown,
    reason = "schema column names like next_run_at / cron_runs read better unquoted"
)]

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use lanting_core::{AgentId, CronJobId, MessageContent, OutboundMessage};
use lanting_db::DbError;
use lanting_db::repo::cron::{
    self, CronJob, NewCronRun, RunOutcome, Schedule, advance_after_run, finish_run, record_run,
};
use lanting_proto::{CronOutcome, CronTick, GatewayToAgent};
use sqlx::SqlitePool;
use tokio::io::AsyncReadExt as _;
use tokio::process::Command;
use tokio::sync::Semaphore;
use tokio::time::{MissedTickBehavior, timeout};
use tracing::{debug, info, warn};

use crate::agent_registry::AgentRegistry;
use crate::webchat::WebChatRouter;

/// Dedicated system user the wake-check subprocess setuid()s to.
/// Created by `install.sh`; missing in dev environments — see [`resolve_wakecheck_creds`].
pub const WAKECHECK_USERNAME: &str = "lanting-wakecheck";

/// Tick cadence.
const TICK_INTERVAL: Duration = Duration::from_secs(60);
/// Per-tick cap on jobs picked up — bounds load when many jobs are due at once.
const TICK_BATCH_LIMIT: u32 = 100;
/// Max wall-clock for any single wake-check subprocess.
const WAKE_CHECK_TIMEOUT: Duration = Duration::from_secs(10);
/// Max stdout bytes captured from a wake-check (64 KiB).
const WAKE_CHECK_STDOUT_CAP: usize = 64 * 1024;
/// Default global concurrency for wake-check subprocesses (16).
const WAKE_CHECK_CONCURRENCY: usize = 16;
/// Max bytes of a `CronResult` output written to disk and broadcast.
const CRON_OUTPUT_CAP: usize = 256 * 1024;
/// How long a dispatched run waits for its `CronResult`; a later result is
/// rejected as expired. Entries are dropped after twice this, after which a
/// result is indistinguishable from an unsolicited one.
const PENDING_RUN_TTL: Duration = Duration::from_secs(2 * 60 * 60);

/// How long a run of a task keeps it from being run now again: one that
/// gave no result in that long (its agent restarted, say) no longer does.
const RUN_NOW_BUSY: Duration = Duration::from_secs(15 * 60);

#[derive(Clone, Copy, Debug)]
struct WakeCheckCreds {
    uid: u32,
    gid: u32,
}

#[derive(Clone, Copy, Debug)]
struct PendingRun {
    agent_id: AgentId,
    job_id: CronJobId,
    dispatched_at: DateTime<Utc>,
    dispatched: Instant,
}

#[derive(Clone)]
pub struct CronScheduler {
    db: SqlitePool,
    registry: AgentRegistry,
    webchat_router: WebChatRouter,
    workspace_root: PathBuf,
    wake_semaphore: Arc<Semaphore>,
    /// Resolved at startup. `Some(_)` only when both:
    /// - the `lanting-wakecheck` user exists on this host, AND
    /// - the gateway is running as root (a non-root gateway cannot `setuid`).
    ///
    /// `None` means wake-check scripts are not run (jobs always wake)
    /// unless `LANTING_WAKECHECK_UNISOLATED` opts into running them as the
    /// gateway's UID; a warning was logged at startup either way.
    wakecheck_creds: Option<WakeCheckCreds>,
    allow_unisolated_wakecheck: bool,
    /// A proxy says who is calling (`trust_header`).
    multi_user: bool,
    /// Runs sent to an agent and not yet answered, keyed by `run_id`.
    pending: Arc<Mutex<HashMap<String, PendingRun>>>,
    /// The day each job last told its conversation that a run failed.
    failure_notices: Arc<Mutex<HashMap<CronJobId, chrono::NaiveDate>>>,
}

/// `deliver` of a job whose output goes to one conversation: this prefix
/// and the conversation's channel id.
pub const DELIVER_CONVERSATION: &str = "conversation:";

/// Why an agent's jobs are held.
pub const HELD: &str = "can_schedule_cron is off in the agent's policy";

impl CronScheduler {
    pub fn new(
        db: SqlitePool,
        registry: AgentRegistry,
        webchat_router: WebChatRouter,
        workspace_root: PathBuf,
    ) -> Self {
        let wakecheck_creds = resolve_wakecheck_creds();
        let allow_unisolated_wakecheck = matches!(
            std::env::var("LANTING_WAKECHECK_UNISOLATED").as_deref(),
            Ok("1" | "true")
        );
        if wakecheck_creds.is_none() {
            if allow_unisolated_wakecheck {
                warn!(
                    "LANTING_WAKECHECK_UNISOLATED is set: wake-check scripts run as the gateway UID \
                     and can read its memory, database and config; use only on a trusted dev host"
                );
            } else {
                warn!(
                    "wake-check scripts are disabled (jobs with a wake_check always wake) because \
                     they cannot run as the dedicated lanting-wakecheck user"
                );
            }
        }
        Self {
            db,
            registry,
            webchat_router,
            workspace_root,
            wake_semaphore: Arc::new(Semaphore::new(WAKE_CHECK_CONCURRENCY)),
            wakecheck_creds,
            allow_unisolated_wakecheck,
            multi_user: false,
            pending: Arc::new(Mutex::new(HashMap::new())),
            failure_notices: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    fn pending_runs(&self) -> MutexGuard<'_, HashMap<String, PendingRun>> {
        self.pending.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Record a run of `job_id` about to be sent now, unless one of it is
    /// still going (younger than [`RUN_NOW_BUSY`]): checked and recorded
    /// under one lock, so two at once do not both pass. Its id.
    fn track_run_now(&self, agent_id: AgentId, job_id: CronJobId) -> Option<String> {
        let mut pending = self.pending_runs();
        if pending
            .values()
            .any(|run| run.job_id == job_id && run.dispatched.elapsed() < RUN_NOW_BUSY)
        {
            return None;
        }
        let run_id = uuid::Uuid::now_v7().to_string();
        pending.insert(
            run_id.clone(),
            PendingRun {
                agent_id,
                job_id,
                dispatched_at: Utc::now(),
                dispatched: Instant::now(),
            },
        );
        Some(run_id)
    }

    /// Record a run about to be sent to `agent_id` and return its id.
    fn track_dispatch(&self, agent_id: AgentId, job_id: CronJobId) -> String {
        let run_id = uuid::Uuid::now_v7().to_string();
        let mut pending = self.pending_runs();
        pending.retain(|_, run| run.dispatched.elapsed() < PENDING_RUN_TTL * 2);
        pending.insert(
            run_id.clone(),
            PendingRun {
                agent_id,
                job_id,
                dispatched_at: Utc::now(),
                dispatched: Instant::now(),
            },
        );
        run_id
    }

    /// Remove and return the pending run `run_id` if it was sent to
    /// `agent_id` for `job_id` and has not expired.
    fn take_pending(
        &self,
        agent_id: AgentId,
        job_id: CronJobId,
        run_id: &str,
    ) -> Result<PendingRun, CronError> {
        let mut pending = self.pending_runs();
        let not_pending = || CronError::NotPending(run_id.to_string());
        let run = *pending.get(run_id).ok_or_else(not_pending)?;
        if run.agent_id != agent_id || run.job_id != job_id {
            return Err(not_pending());
        }
        pending.remove(run_id);
        if run.dispatched.elapsed() < PENDING_RUN_TTL {
            Ok(run)
        } else {
            Err(CronError::ExpiredRun(run_id.to_string()))
        }
    }

    /// Run `job` now, as its owner asked (issue #236): without its wake
    /// check, and without moving a recurring schedule; a one-shot that has
    /// not run is done with it. Its result goes where a scheduled run's
    /// does. Not while a run of it is still going. The run's id.
    pub async fn run_now(&self, job: &CronJob) -> Result<String, CronError> {
        if !self.registry.is_connected(job.agent_id).await {
            return Err(CronError::NotRunning);
        }
        let run_id = self
            .track_run_now(job.agent_id, job.id)
            .ok_or(CronError::Busy)?;
        let frame = GatewayToAgent::CronTick(CronTick {
            job_id: job.id.to_string(),
            run_id: run_id.clone(),
            prompt: job.prompt.clone(),
            enabled_toolsets: job.enabled_toolsets.clone(),
            chat: job.chat.clone(),
        });
        if let Err(e) = self.registry.send(job.agent_id, frame).await {
            warn!(job_id = %job.id, error = %e, "could not deliver a CronTick run now");
            self.pending_runs().remove(&run_id);
            return Err(match e {
                crate::agent_registry::SendError::Draining => CronError::Restarting,
                _ => CronError::NotRunning,
            });
        }
        self.note_one_shot(job, &run_id).await;
        // A reminder run now is done: not run again at its time, nor
        // resumed to be.
        if job.enabled
            && matches!(job.schedule, Schedule::At { .. })
            && let Err(e) = cron::finish_one_shot(&self.db, job.id, Utc::now()).await
        {
            warn!(job_id = %job.id, error = %e, "could not mark a one-shot run now as done");
        }
        Ok(run_id)
    }

    /// Note that one-shot `job` was sent as `run_id`: whether it ran is how
    /// one that is done is told from one that was paused.
    async fn note_one_shot(&self, job: &CronJob, run_id: &str) {
        if matches!(job.schedule, Schedule::At { .. })
            && let Err(e) = cron::start_run(&self.db, run_id, job.id, Utc::now()).await
        {
            warn!(job_id = %job.id, error = %e, "could not note that a one-shot ran");
        }
    }

    pub async fn run(self) {
        info!(
            tick_interval_s = TICK_INTERVAL.as_secs(),
            wake_check_concurrency = WAKE_CHECK_CONCURRENCY,
            "cron scheduler started"
        );
        let mut interval = tokio::time::interval(TICK_INTERVAL);
        interval.set_missed_tick_behavior(MissedTickBehavior::Delay);
        // Skip the immediate first fire so we don't double-tick on startup.
        interval.tick().await;
        loop {
            interval.tick().await;
            self.tick_once().await;
        }
    }

    async fn tick_once(&self) {
        let now = Utc::now();
        let held = match self.hold(now).await {
            Ok(held) => held,
            Err(e) => {
                warn!(error = %e, "could not read whose jobs are due");
                return;
            }
        };
        let due = match cron::list_due(&self.db, now, TICK_BATCH_LIMIT, &held).await {
            Ok(d) => d,
            Err(e) => {
                warn!(error = %e, "list_due failed");
                return;
            }
        };
        if due.is_empty() {
            return;
        }
        debug!(count = due.len(), "dispatching due cron jobs");
        for job in due {
            let scheduler = self.clone();
            tokio::spawn(async move { scheduler.dispatch(job, now).await });
        }
    }

    /// The agents with jobs due at `now` that may not run, their recurring
    /// ones moved on to their next time. Left out of the tick's batch as a
    /// whole: one-shots waiting in it would keep other agents' jobs out.
    /// Those of an agent whose policy cannot be read wait for the next tick,
    /// their time not skipped.
    async fn hold(&self, now: DateTime<Utc>) -> Result<Vec<AgentId>, DbError> {
        let mut held = Vec::new();
        for agent_id in cron::agents_due(&self.db, now).await? {
            let agent = match lanting_db::repo::agents::find_by_id(&self.db, agent_id).await {
                Ok(Some(agent)) => agent,
                Ok(None) => continue,
                Err(e) => {
                    warn!(%agent_id, error = %e, "could not read whose jobs are due; not run in this tick");
                    held.push(agent_id);
                    continue;
                }
            };
            let Some(policy) =
                crate::policy_resolver::read_for_session(&self.db, &agent, self.multi_user).await
            else {
                warn!(%agent_id, "could not read the agent's policy; its due jobs wait for the next tick");
                held.push(agent_id);
                continue;
            };
            if policy.permissions.can_schedule_cron {
                continue;
            }
            debug!(%agent_id, "scheduled jobs held (can_schedule_cron=false)");
            held.push(agent_id);
            if let Err(e) = cron::skip_due(&self.db, agent_id, now).await {
                warn!(%agent_id, error = %e, "could not move held jobs on to their next time");
            }
        }
        Ok(held)
    }

    /// Fire one due job. `tick_at` is when the tick that found it due
    /// started: the schedule advances to the first slot after it, so a
    /// dispatch delayed by a wake check or a full agent queue does not
    /// skip a slot that the next tick would have run.
    async fn dispatch(&self, job: CronJob, tick_at: DateTime<Utc>) {
        let agent_id = job.agent_id;
        let job_id = job.id;

        // 1. Optional wake check.
        if let Some(script) = &job.wake_check
            && self.may_run_wake_check(&job).await
        {
            let wake = self.run_wake_check(script).await;
            if !wake {
                debug!(%job_id, "wake_check returned skip; recording skipped run");
                let now = Utc::now();
                let _ = record_run(
                    &self.db,
                    NewCronRun {
                        job_id,
                        started_at: now,
                        finished_at: Some(now),
                        output_path: "",
                        silent: true,
                        error: Some(SKIPPED_BY_WAKE_CHECK),
                    },
                )
                .await;
                crate::metrics::cron_run("skipped");
                let _ = advance_after_run(&self.db, &job, tick_at).await;
                return;
            }
        }

        // 2. Agent must be connected; otherwise we re-fire at the next tick.
        if !self.registry.is_connected(agent_id).await {
            warn!(%job_id, %agent_id, "agent not connected; re-trying next tick");
            return;
        }

        // 3. Send CronTick. Advance schedule eagerly so we don't double-fire if
        //    the agent takes a while; the next tick will see the new next_run_at.
        let run_id = self.track_dispatch(agent_id, job_id);
        let frame = GatewayToAgent::CronTick(CronTick {
            job_id: job_id.to_string(),
            run_id: run_id.clone(),
            prompt: job.prompt.clone(),
            enabled_toolsets: job.enabled_toolsets.clone(),
            chat: job.chat.clone(),
        });
        if let Err(e) = self.registry.send(agent_id, frame).await {
            warn!(%job_id, %agent_id, error = %e, "could not deliver CronTick");
            self.pending_runs().remove(&run_id);
            crate::metrics::cron_run("failure");
            return;
        }
        self.note_one_shot(&job, &run_id).await;
        if let Err(e) = advance_after_run(&self.db, &job, tick_at).await {
            warn!(%job_id, error = %e, "advance_after_run failed");
        }
        debug!(%job_id, %agent_id, "cron tick dispatched");
    }

    /// For whom the scheduler runs, where a proxy says who is calling.
    #[must_use]
    pub fn with_multi_user(mut self, multi_user: bool) -> Self {
        self.multi_user = multi_user;
        self
    }

    /// Whether the policy of the job's agent lets its script run, now: it may
    /// not have when the job was made, or not any more. Without it the job
    /// runs as one that has none.
    async fn may_run_wake_check(&self, job: &CronJob) -> bool {
        let agent = match lanting_db::repo::agents::find_by_id(&self.db, job.agent_id).await {
            Ok(Some(agent)) => agent,
            Ok(None) => return false,
            Err(e) => {
                warn!(job_id = %job.id, error = %e, "could not read whose a wake-check is; not run");
                return false;
            }
        };
        let policy = crate::policy_resolver::for_session(&self.db, &agent, self.multi_user).await;
        let may = policy.permissions.can_run_wake_checks;
        if !may {
            debug!(
                job_id = %job.id,
                agent_id = %job.agent_id,
                "wake-check not run (can_run_wake_checks=false); waking"
            );
        }
        may
    }

    /// Run a wake-check script gateway-side. Fails open: timeout, non-zero
    /// exit, or any parse error → wake. Only an explicit `{"wake": false}`
    /// JSON on the last stdout line skips. Bounded by a global semaphore so
    /// one tenant can't starve others.
    pub(crate) async fn run_wake_check(&self, script: &str) -> bool {
        let Ok(_permit) = self.wake_semaphore.clone().acquire_owned().await else {
            warn!("wake-check semaphore closed; failing open");
            return true;
        };

        if self.wakecheck_creds.is_none() && !self.allow_unisolated_wakecheck {
            debug!("wake-check skipped: no dedicated wake-check user; waking");
            return true;
        }

        let mut cmd = Command::new("sh");
        cmd.arg("-c")
            .arg(script)
            .env_clear()
            .env("PATH", "/usr/local/bin:/usr/bin:/bin")
            .env("HOME", "/")
            .current_dir("/")
            .process_group(0)
            .kill_on_drop(true);

        // Killed before the gateway when the host runs out of memory (issue
        // #514). First, while still root below: a root gateway then also
        // sets the least the script may lower it to. Its stderr is not
        // read, so a script whose score cannot be raised is not run (a
        // wake-check that fails wakes the agent).
        #[cfg(target_os = "linux")]
        lanting_spawner::ns_setup::require_agent_oom_score(cmd.as_std_mut());

        // Wake-checks run as a dedicated unprivileged UID,
        // distinct from the gateway's. Resolved at startup; only effective
        // when the gateway runs as root (otherwise `setuid` is impossible
        // and we already logged the downgrade). The ids change after the
        // score above.
        #[cfg(target_os = "linux")]
        if let Some(creds) = self.wakecheck_creds {
            lanting_spawner::ns_setup::drop_ids(cmd.as_std_mut(), creds.uid, creds.gid);
        }
        #[cfg(all(unix, not(target_os = "linux")))]
        if let Some(creds) = self.wakecheck_creds {
            cmd.uid(creds.uid).gid(creds.gid);
        }

        // stderr goes to /dev/null, so only stdout is ever buffered here.
        cmd.stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null());
        Self::wake_check_stdout(&mut cmd)
            .await
            .is_none_or(|stdout| Self::decide_wake(&stdout))
    }

    /// Spawn the wake-check and read at most [`WAKE_CHECK_STDOUT_CAP`] bytes
    /// of its stdout. `None` (fail open) on spawn/read errors, on timeout,
    /// and as soon as the script writes more than the cap. The script's
    /// process group is killed in every case, so nothing it started in the
    /// background outlives the check.
    async fn wake_check_stdout(cmd: &mut Command) -> Option<Vec<u8>> {
        let mut child = match cmd.spawn() {
            Ok(child) => child,
            Err(e) => {
                warn!(error = %e, "wake-check exec failed; failing open");
                return None;
            }
        };
        let pgid = child.id().and_then(|pid| libc::pid_t::try_from(pid).ok());
        let Some(stdout) = child.stdout.take() else {
            warn!("wake-check stdout was not piped; failing open");
            kill_group(pgid);
            return None;
        };
        let limit = u64::try_from(WAKE_CHECK_STDOUT_CAP)
            .unwrap_or(u64::MAX)
            .saturating_add(1);
        let run = async {
            let mut buf = Vec::new();
            stdout.take(limit).read_to_end(&mut buf).await?;
            if buf.len() > WAKE_CHECK_STDOUT_CAP {
                return Ok(None);
            }
            // EOF: the script closed stdout. Kill the group before reaping
            // the leader (an unreaped leader keeps the pgid from being
            // reused), so background children die with it.
            kill_group(pgid);
            child.wait().await?;
            Ok::<_, std::io::Error>(Some(buf))
        };
        match timeout(WAKE_CHECK_TIMEOUT, run).await {
            Ok(Ok(Some(buf))) => Some(buf),
            Ok(Ok(None)) => {
                warn!(
                    cap = WAKE_CHECK_STDOUT_CAP,
                    "wake-check stdout exceeded the cap; killed, failing open"
                );
                kill_group(pgid);
                None
            }
            Ok(Err(e)) => {
                warn!(error = %e, "wake-check read failed; failing open");
                kill_group(pgid);
                None
            }
            Err(_) => {
                warn!(
                    timeout_s = WAKE_CHECK_TIMEOUT.as_secs(),
                    "wake-check timed out; failing open"
                );
                kill_group(pgid);
                None
            }
        }
    }

    fn decide_wake(stdout: &[u8]) -> bool {
        // Last non-empty line of stdout.
        let stdout_str = String::from_utf8_lossy(stdout);
        let last_line = stdout_str
            .lines()
            .map(str::trim)
            .rfind(|l| !l.is_empty())
            .unwrap_or("");

        // The JSON key is `wakeAgent` to match the Hermes Agent convention —
        // users can paste their existing Hermes wake-gate scripts unchanged.
        // Anything other than an explicit `false` (including missing key,
        // malformed JSON, non-JSON output) means "wake".
        let wake = serde_json::from_str::<serde_json::Value>(last_line)
            .ok()
            .and_then(|v| v.get("wakeAgent").and_then(serde_json::Value::as_bool))
            .unwrap_or(true);

        debug!(wake, "wake_check decision");
        wake
    }

    /// Called by the agent socket handler when the runtime returns a
    /// `CronResult` frame. Accepts it only for a run dispatched to
    /// `agent_id` that is still pending, then persists the output (capped at
    /// [`CRON_OUTPUT_CAP`]) to disk and records a `cron_runs` row. Unless
    /// `silent`, a `webchat` job's output is broadcast to the agent's open
    /// WebChat sessions; a `conversation:` job's output, and once a day a
    /// note that a run failed, is returned for the caller to send to that
    /// conversation like the agent's own messages. `local` jobs only store.
    pub async fn record_result(
        &self,
        agent_id: AgentId,
        mut result: lanting_proto::CronResult,
    ) -> Result<Option<OutboundMessage>, CronError> {
        use std::str::FromStr as _;
        let job_id = CronJobId::from_str(&result.job_id)
            .map_err(|_| CronError::InvalidJobId(result.job_id.clone()))?;
        let run = self.take_pending(agent_id, job_id, &result.run_id)?;

        let job = cron::find_by_id(&self.db, job_id)
            .await?
            .ok_or(CronError::UnknownJob(job_id))?;
        if job.agent_id != agent_id {
            return Err(CronError::AgentMismatch);
        }

        if result.output.len() > CRON_OUTPUT_CAP {
            warn!(
                %job_id,
                bytes = result.output.len(),
                cap = CRON_OUTPUT_CAP,
                "cron output truncated"
            );
            let end = result.output.floor_char_boundary(CRON_OUTPUT_CAP);
            result.output.truncate(end);
        }

        let now = Utc::now();
        let timestamp = now.format("%Y%m%dT%H%M%SZ");
        let output_dir = self
            .workspace_root
            .join(agent_id.to_string())
            .join("cron")
            .join(&result.job_id);
        if let Err(e) = tokio::fs::create_dir_all(&output_dir).await {
            warn!(error = %e, dir = %output_dir.display(), "create_dir_all for cron output failed");
            crate::metrics::cron_run("failure");
            return Err(CronError::Io(e));
        }
        // The run's id keeps two runs in one second apart.
        let output_path = output_dir.join(format!("{timestamp}-{}.md", result.run_id));
        if let Err(e) = tokio::fs::write(&output_path, &result.output).await {
            warn!(error = %e, file = %output_path.display(), "writing cron output failed");
            crate::metrics::cron_run("failure");
            return Err(CronError::Io(e));
        }

        let (outcome, error_text) = match &result.outcome {
            CronOutcome::Success => (RunOutcome::Success, None),
            CronOutcome::Error { message } => (RunOutcome::Error, Some(message.clone())),
        };
        crate::metrics::cron_run(match outcome {
            RunOutcome::Success => "success",
            _ => "failure",
        });

        finish_run(
            &self.db,
            &result.run_id,
            NewCronRun {
                job_id,
                started_at: run.dispatched_at,
                finished_at: Some(now),
                output_path: output_path.to_string_lossy().as_ref(),
                silent: result.silent,
                error: error_text.as_deref(),
            },
        )
        .await?;

        let conversation = job.deliver.strip_prefix(DELIVER_CONVERSATION);
        let text = |text: String| MessageContent::Text { text };
        match (&outcome, conversation) {
            (RunOutcome::Success, _) if result.silent => Ok(None),
            (RunOutcome::Success, Some(channel_id)) => Ok(Some(OutboundMessage {
                conversation: job.chat.clone(),
                channel_id: channel_id.to_string(),
                content: text(result.output),
                reply_to: None,
                buttons: Vec::new(),
                poll: None,
                partial: false,
                last: false,
            })),
            (RunOutcome::Success, None) if job.deliver == "webchat" => {
                let outbound = OutboundMessage {
                    conversation: job.chat.clone(),
                    channel_id: "broadcast".into(),
                    content: text(result.output),
                    reply_to: None,
                    buttons: Vec::new(),
                    poll: None,
                    partial: false,
                    last: false,
                };
                let n = self.webchat_router.broadcast(agent_id, outbound).await;
                debug!(%job_id, sessions = n, "cron output broadcast");
                Ok(None)
            }
            (RunOutcome::Error, target)
                if (target.is_some() || job.deliver == "webchat")
                    && self.first_failure_today(job_id, now) =>
            {
                let reason: String = error_text
                    .as_deref()
                    .unwrap_or("unknown error")
                    .chars()
                    .take(200)
                    .collect();
                let language = lanting_db::repo::agents::find_by_id(&self.db, agent_id)
                    .await
                    .ok()
                    .flatten()
                    .map(|a| lanting_core::Language::of_config(&a.config))
                    .unwrap_or_default();
                let notice = OutboundMessage {
                    conversation: job.chat.clone(),
                    channel_id: target.unwrap_or("broadcast").to_string(),
                    content: text(language.pick(
                        format!(
                            "(The scheduled task \"{}\" failed: {reason}. I will not report it \
                             again today.)",
                            job.name
                        ),
                        format!(
                            "（定时任务「{}」失败了：{reason}。今天不会再报告这个任务。）",
                            job.name
                        ),
                    )),
                    reply_to: None,
                    buttons: Vec::new(),
                    poll: None,
                    partial: false,
                    last: false,
                };
                if target.is_some() {
                    Ok(Some(notice))
                } else {
                    self.webchat_router.broadcast(agent_id, notice).await;
                    Ok(None)
                }
            }
            _ => Ok(None),
        }
    }

    /// True the first time `job` fails on `now`'s UTC day.
    fn first_failure_today(&self, job: CronJobId, now: DateTime<Utc>) -> bool {
        let today = now.date_naive();
        let mut notices = self
            .failure_notices
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        notices.retain(|_, day| *day == today);
        notices.insert(job, today) != Some(today)
    }
}

const SKIPPED_BY_WAKE_CHECK: &str = "skipped: wake_check returned wake=false";

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum CronError {
    #[error("invalid job id: {0:?}")]
    InvalidJobId(String),
    #[error("unknown job: {0}")]
    UnknownJob(lanting_core::CronJobId),
    #[error("agent does not own job")]
    AgentMismatch,
    #[error("no pending run {0:?} for this agent and job")]
    NotPending(String),
    #[error("result for an expired run {0:?}")]
    ExpiredRun(String),
    #[error("the agent is not running")]
    NotRunning,
    #[error("the gateway is restarting")]
    Restarting,
    #[error("a run of this task is still going")]
    Busy,
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("db: {0}")]
    Db(#[from] DbError),
}

pub fn describe_schedule(s: &Schedule) -> String {
    match s {
        Schedule::Interval { seconds } => format!("every {seconds}s"),
        Schedule::At { instant } => format!("once at {}", instant.to_rfc3339()),
        Schedule::Calendar(c) => format!("cron {} in {}", c.expr(), c.zone()),
    }
}

/// Resolve the `lanting-wakecheck` UID/GID and decide whether we can actually
/// drop privs to it. Logged loudly so operators see when production
/// isolation is degraded.
#[cfg(unix)]
fn resolve_wakecheck_creds() -> Option<WakeCheckCreds> {
    let Some(c) = lookup_user(WAKECHECK_USERNAME) else {
        warn!(
            user = WAKECHECK_USERNAME,
            "user not found; wake-check scripts cannot be isolated. \
             Run install.sh (or `useradd --system --no-create-home --shell /usr/sbin/nologin lanting-wakecheck`) \
             to enable that isolation."
        );
        return None;
    };
    if c.uid == 0 || c.gid == 0 {
        warn!(
            user = WAKECHECK_USERNAME,
            uid = c.uid,
            gid = c.gid,
            "wake-check user resolves to uid or gid 0; refusing to use it, so wake-check \
             scripts cannot be isolated."
        );
        return None;
    }
    if !running_as_root() {
        warn!(
            user = WAKECHECK_USERNAME,
            uid = c.uid,
            "wake-check user resolved but gateway is not root; \
             cannot setuid, so wake-check scripts cannot be isolated. \
             Production deployments need root or CAP_SETUID."
        );
        return None;
    }
    info!(
        user = WAKECHECK_USERNAME,
        uid = c.uid,
        gid = c.gid,
        "wake-check setuid creds active"
    );
    Some(c)
}

#[cfg(not(unix))]
const fn resolve_wakecheck_creds() -> Option<WakeCheckCreds> {
    None
}

fn kill_group(pgid: Option<libc::pid_t>) {
    if let Some(pgid) = pgid {
        // SAFETY: plain syscall on the process group created for this
        // wake-check (`process_group(0)` in `run_wake_check`).
        unsafe {
            libc::killpg(pgid, libc::SIGKILL);
        }
    }
}

#[cfg(unix)]
fn running_as_root() -> bool {
    // SAFETY: `getuid` is async-signal-safe and always succeeds.
    unsafe { libc::getuid() == 0 }
}

#[cfg(unix)]
fn lookup_user(name: &str) -> Option<WakeCheckCreds> {
    let cname = std::ffi::CString::new(name).ok()?;
    // 4 KiB is the conventional safe size for `_SC_GETPW_R_SIZE_MAX` callers.
    let mut buf = vec![0u8; 4096];
    let mut pwd = std::mem::MaybeUninit::<libc::passwd>::uninit();
    let mut result: *mut libc::passwd = std::ptr::null_mut();

    // SAFETY: pointers are valid for the duration of the call; buffer is
    // sized appropriately for typical passwd entries.
    let rc = unsafe {
        libc::getpwnam_r(
            cname.as_ptr(),
            pwd.as_mut_ptr(),
            buf.as_mut_ptr().cast::<libc::c_char>(),
            buf.len(),
            &raw mut result,
        )
    };
    if rc != 0 || result.is_null() {
        return None;
    }
    // SAFETY: rc == 0 with non-null `result` means `pwd` is initialised.
    let pwd = unsafe { pwd.assume_init() };
    Some(WakeCheckCreds {
        uid: pwd.pw_uid,
        gid: pwd.pw_gid,
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used, clippy::unwrap_used)]

    use super::*;

    fn make_scheduler(db: SqlitePool) -> CronScheduler {
        let mut s = CronScheduler::new(
            db,
            AgentRegistry::new(),
            WebChatRouter::new(),
            std::env::temp_dir().join(format!("lanting-cron-{}", uuid::Uuid::now_v7())),
        );
        s.allow_unisolated_wakecheck = true;
        s
    }

    #[tokio::test]
    async fn a_wake_check_runs_only_where_the_policy_lets_it() {
        let db = lanting_db::connect_in_memory().await.expect("db");
        let owner = lanting_db::repo::users::ensure_default(&db)
            .await
            .expect("owner");
        let agent = lanting_db::repo::agents::create(
            &db,
            lanting_db::repo::agents::NewAgent {
                owner_id: owner.id,
                team_id: None,
                name: "a",
                config: serde_json::json!({}),
            },
        )
        .await
        .expect("agent");
        let marker = std::env::temp_dir().join(format!("lanting-wake-{}", uuid::Uuid::now_v7()));
        let script = format!(
            "touch {}; echo '{{\"wakeAgent\": false}}'",
            marker.display()
        );
        let job = lanting_db::repo::cron::create(
            &db,
            lanting_db::repo::cron::NewCronJob {
                chat: None,
                agent_id: agent.id,
                name: "j",
                prompt: "p",
                schedule: &lanting_db::repo::cron::Schedule::Interval { seconds: 60 },
                next_run_at: Utc::now(),
                wake_check: Some(&script),
                deliver: "broadcast",
                enabled_toolsets: &[],
            },
        )
        .await
        .expect("job");
        // Made before its owner was a member among others.
        let s = make_scheduler(db.clone()).with_multi_user(true);
        s.dispatch(job.clone(), Utc::now()).await;
        assert!(!marker.exists(), "not run for a member");
        let s = make_scheduler(db);
        s.dispatch(job, Utc::now()).await;
        assert!(marker.exists(), "run for who has the host");
        let _ = std::fs::remove_file(&marker);
    }

    #[tokio::test]
    async fn wake_check_is_not_executed_without_isolation() {
        let pool = lanting_db::connect_in_memory().await.expect("db");
        let mut s = make_scheduler(pool);
        s.wakecheck_creds = None;
        s.allow_unisolated_wakecheck = false;
        let marker = std::env::temp_dir().join(format!("lanting-wake-{}", uuid::Uuid::now_v7()));
        let script = format!(
            "touch {}; echo '{{\"wakeAgent\": false}}'",
            marker.display()
        );
        assert!(s.run_wake_check(&script).await);
        assert!(!marker.exists(), "script must not run without isolation");

        s.allow_unisolated_wakecheck = true;
        assert!(!s.run_wake_check(&script).await);
        assert!(marker.exists(), "control: the opted-in script does run");
        let _ = std::fs::remove_file(&marker);
    }

    #[tokio::test]
    async fn wake_check_runs_with_a_cleared_environment() {
        let pool = lanting_db::connect_in_memory().await.expect("db");
        let s = make_scheduler(pool);
        assert!(
            std::env::var_os("CARGO").is_some(),
            "cargo sets CARGO for tests"
        );
        assert!(
            !s.run_wake_check("[ -z \"${CARGO:-}\" ] && echo '{\"wakeAgent\": false}'")
                .await
        );
    }

    #[tokio::test]
    async fn wake_check_default_wakes_when_script_succeeds_silently() {
        let pool = lanting_db::connect_in_memory().await.expect("db");
        let s = make_scheduler(pool);
        // Script writes nothing → no JSON → fail-open default = wake.
        assert!(s.run_wake_check("true").await);
    }

    #[tokio::test]
    async fn wake_check_skip_when_last_line_is_wake_agent_false() {
        let pool = lanting_db::connect_in_memory().await.expect("db");
        let s = make_scheduler(pool);
        // `wakeAgent` is the Hermes Agent convention — keeping the same key
        // means users can paste their existing wake-gate scripts unchanged.
        assert!(
            !s.run_wake_check("printf 'noise\\n{\"wakeAgent\": false}\\n'")
                .await
        );
    }

    #[tokio::test]
    async fn wake_check_wake_when_last_line_is_wake_agent_true() {
        let pool = lanting_db::connect_in_memory().await.expect("db");
        let s = make_scheduler(pool);
        assert!(s.run_wake_check("echo '{\"wakeAgent\": true}'").await);
    }

    #[tokio::test]
    async fn wake_check_unrecognised_keys_fail_open() {
        // Anything other than `{"wakeAgent": false}` must wake — fail-open
        // is the safer default and matches Hermes's behaviour. Tests both
        // misspelled keys and the bare `wake` shorthand from older prototypes.
        let pool = lanting_db::connect_in_memory().await.expect("db");
        let s = make_scheduler(pool);
        assert!(s.run_wake_check("echo '{\"wake\": false}'").await);
        assert!(s.run_wake_check("echo '{\"WakeAgent\": false}'").await);
    }

    #[tokio::test]
    async fn wake_check_fails_open_on_nonzero_exit() {
        let pool = lanting_db::connect_in_memory().await.expect("db");
        let s = make_scheduler(pool);
        // `false` exits 1; output empty; no JSON → wake (fail-open).
        assert!(s.run_wake_check("false").await);
    }

    #[tokio::test]
    async fn wake_check_fails_open_on_timeout() {
        let pool = lanting_db::connect_in_memory().await.expect("db");
        let s = make_scheduler(pool);
        // Intentionally exceed the 10s timeout. Fail open = wake.
        assert!(s.run_wake_check("sleep 12").await);
    }

    #[tokio::test]
    async fn wake_check_ignores_non_json_last_lines() {
        let pool = lanting_db::connect_in_memory().await.expect("db");
        let s = make_scheduler(pool);
        assert!(s.run_wake_check("echo 'definitely not json'").await);
    }

    #[tokio::test]
    async fn endless_wake_check_output_is_cut_at_the_cap() {
        let pool = lanting_db::connect_in_memory().await.expect("db");
        let s = make_scheduler(pool);
        let marker = std::env::temp_dir().join(format!("lanting-wake-{}", uuid::Uuid::now_v7()));
        let started = Instant::now();
        assert!(
            s.run_wake_check(&format!("yes; touch {}", marker.display()))
                .await,
            "over-cap output fails open"
        );
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "reading must stop at the cap, not at the timeout: {:?}",
            started.elapsed()
        );
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!marker.exists(), "the script must be killed at the cap");
    }

    #[tokio::test]
    async fn wake_check_output_at_the_cap_is_still_parsed() {
        let pool = lanting_db::connect_in_memory().await.expect("db");
        let s = make_scheduler(pool);
        let line = "{\"wakeAgent\": false}\n";
        let padding = WAKE_CHECK_STDOUT_CAP - line.len() - 1;
        let script = format!(
            "head -c {padding} /dev/zero | tr '\\0' a; echo; printf '{{\"wakeAgent\": false}}\\n'"
        );
        assert!(!s.run_wake_check(&script).await);
    }

    fn process_gone(pid: &str) -> bool {
        match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            Err(_) => true,
            // Killed but not yet reaped by init.
            Ok(stat) => stat
                .rsplit_once(')')
                .is_some_and(|(_, rest)| rest.trim_start().starts_with('Z')),
        }
    }

    #[tokio::test]
    async fn wake_check_background_children_are_killed() {
        let pool = lanting_db::connect_in_memory().await.expect("db");
        let s = make_scheduler(pool);
        let pidfile = std::env::temp_dir().join(format!("lanting-wake-{}", uuid::Uuid::now_v7()));
        let script = format!(
            "sleep 60 >/dev/null 2>&1 & echo $! > {}; echo '{{\"wakeAgent\": false}}'",
            pidfile.display()
        );
        assert!(!s.run_wake_check(&script).await, "the result still counts");
        let pid = std::fs::read_to_string(&pidfile).expect("pid file");
        let pid = pid.trim();
        let _ = std::fs::remove_file(&pidfile);
        let deadline = Instant::now() + Duration::from_secs(3);
        while !process_gone(pid) && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(
            process_gone(pid),
            "background child {pid} outlived the check"
        );
    }

    async fn job_fixture(pool: &SqlitePool) -> (AgentId, CronJobId) {
        use lanting_db::repo::agents::{NewAgent, create as create_agent};
        use lanting_db::repo::users::{NewUser, create as create_user};
        let user = create_user(pool, NewUser { display_name: "u" })
            .await
            .expect("user");
        let agent = create_agent(
            pool,
            NewAgent {
                owner_id: user.id,
                team_id: None,
                name: "a",
                config: serde_json::json!({}),
            },
        )
        .await
        .expect("agent");
        let job = lanting_db::repo::cron::create(
            pool,
            lanting_db::repo::cron::NewCronJob {
                chat: None,
                agent_id: agent.id,
                name: "j",
                prompt: "p",
                schedule: &Schedule::Interval { seconds: 3600 },
                next_run_at: Utc::now(),
                wake_check: None,
                deliver: "local",
                enabled_toolsets: &[],
            },
        )
        .await
        .expect("job");
        (agent.id, job.id)
    }

    fn result_for(job_id: CronJobId, run_id: &str, output: String) -> lanting_proto::CronResult {
        lanting_proto::CronResult {
            job_id: job_id.to_string(),
            run_id: run_id.into(),
            outcome: CronOutcome::Success,
            output,
            silent: true,
        }
    }

    #[tokio::test]
    async fn a_task_run_now_goes_to_its_agent_and_keeps_its_schedule() {
        let pool = lanting_db::connect_in_memory().await.expect("db");
        let s = make_scheduler(pool.clone());
        let (agent_id, job_id) = job_fixture(&pool).await;
        let job = cron::find_by_id(&pool, job_id)
            .await
            .expect("find")
            .expect("job");
        assert!(matches!(s.run_now(&job).await, Err(CronError::NotRunning)));

        s.registry
            .register(lanting_spawner::AgentHandle::new(agent_id, 1))
            .await;
        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        s.registry.attach(agent_id, tx).await.expect("attach");
        let run_id = s.run_now(&job).await.expect("run");
        let Some(GatewayToAgent::CronTick(tick)) = rx.recv().await else {
            panic!("a cron tick");
        };
        assert_eq!(
            (tick.job_id, tick.run_id.clone(), tick.prompt),
            (job_id.to_string(), run_id.clone(), "p".to_string())
        );
        let after = cron::find_by_id(&pool, job_id)
            .await
            .expect("find")
            .expect("job");
        assert_eq!(
            after.next_run_at, job.next_run_at,
            "the schedule does not move"
        );
        assert!(
            matches!(s.run_now(&job).await, Err(CronError::Busy)),
            "not again while it is going"
        );
        s.record_result(agent_id, result_for(job_id, &run_id, "done".into()))
            .await
            .expect("its result is taken as a run's");
        let runs = cron::list_runs_for_job(&pool, job_id, 10)
            .await
            .expect("runs");
        assert_eq!(runs.len(), 1);
        assert!(
            runs[0].output_path.contains(&run_id),
            "{}",
            runs[0].output_path
        );
        assert!(after.enabled, "a recurring task stays as it was");

        // A paused task runs, and stays paused.
        cron::set_enabled(&pool, job_id, false)
            .await
            .expect("pause");
        let paused = cron::find_by_id(&pool, job_id)
            .await
            .expect("find")
            .expect("job");
        s.run_now(&paused).await.expect("run paused");
        assert!(rx.recv().await.is_some());
        let still = cron::find_by_id(&pool, job_id)
            .await
            .expect("find")
            .expect("job");
        assert!(!still.enabled);

        // A reminder run now is done: it does not run again at its time.
        let at = Utc::now() + chrono::Duration::hours(1);
        let one = lanting_db::repo::cron::create(
            &pool,
            lanting_db::repo::cron::NewCronJob {
                chat: None,
                agent_id,
                name: "r",
                prompt: "call Anna",
                schedule: &Schedule::At { instant: at },
                next_run_at: at,
                wake_check: None,
                deliver: "local",
                enabled_toolsets: &[],
            },
        )
        .await
        .expect("one-shot");
        s.run_now(&one).await.expect("run one-shot");
        assert!(rx.recv().await.is_some());
        let done = cron::find_by_id(&pool, one.id)
            .await
            .expect("find")
            .expect("job");
        assert!(!done.enabled, "a one-shot run now is not run again");
        assert!(
            matches!(done.schedule, Schedule::At { instant } if instant <= Utc::now()),
            "and is done, not paused: {:?}",
            done.schedule
        );
    }

    #[tokio::test]
    async fn jobs_are_held_while_the_policy_does_not_let_the_agent_schedule() {
        use lanting_db::repo::agents::{NewAgent, create as create_agent, update_config};
        let pool = lanting_db::connect_in_memory().await.expect("db");
        let owner = lanting_db::repo::users::ensure_default(&pool)
            .await
            .expect("owner")
            .id;
        let config =
            |on: bool| serde_json::json!({"policy": {"permissions": {"can_schedule_cron": on}}});
        let s = make_scheduler(pool.clone());
        let connect = async |name: &str, on: bool| {
            let new = NewAgent {
                owner_id: owner,
                team_id: None,
                name,
                config: config(on),
            };
            let id = create_agent(&pool, new).await.expect("agent").id;
            s.registry
                .register(lanting_spawner::AgentHandle::new(id, 1))
                .await;
            let (tx, rx) = tokio::sync::mpsc::channel(8);
            s.registry.attach(id, tx).await.expect("attach");
            (id, rx)
        };
        let hour_ago = Utc::now() - chrono::Duration::hours(1);
        let once = Schedule::At { instant: hour_ago };
        let job = async |agent_id: AgentId, name: &str, schedule: &Schedule| {
            let new = cron::NewCronJob {
                chat: None,
                agent_id,
                name,
                prompt: name,
                schedule,
                next_run_at: hour_ago,
                wake_check: None,
                deliver: "local",
                enabled_toolsets: &[],
            };
            cron::create(&pool, new).await.expect("job").id
        };
        let find = async |id: CronJobId| {
            cron::find_by_id(&pool, id)
                .await
                .expect("find")
                .expect("job")
        };
        // What an agent was sent, until nothing comes for a while.
        async fn sent(rx: &mut tokio::sync::mpsc::Receiver<GatewayToAgent>) -> Vec<String> {
            let mut prompts = Vec::new();
            while let Ok(Some(frame)) = timeout(Duration::from_millis(400), rx.recv()).await {
                let GatewayToAgent::CronTick(tick) = frame else {
                    panic!("a cron tick");
                };
                prompts.push(tick.prompt);
            }
            prompts.sort();
            prompts
        }

        let (held, mut held_rx) = connect("held", false).await;
        let every = job(held, "every", &Schedule::Interval { seconds: 1 }).await;
        let reminder = job(held, "reminder", &once).await;
        let paused = job(held, "paused", &Schedule::Interval { seconds: 1 }).await;
        cron::set_enabled(&pool, paused, false)
            .await
            .expect("pause");
        // More held one-shots than one tick takes, due as long as another
        // agent's job.
        let (crowd, _crowd_rx) = connect("crowd", false).await;
        for _ in 0..TICK_BATCH_LIMIT {
            job(crowd, "waiting", &once).await;
        }
        let (free, mut free_rx) = connect("free", true).await;
        job(free, "free", &once).await;

        for _ in 0..2 {
            s.tick_once().await;
        }
        assert_eq!(sent(&mut free_rx).await, ["free"], "others go on");
        assert!(sent(&mut held_rx).await.is_empty(), "held");
        assert!(find(every).await.next_run_at > hour_ago + chrono::Duration::minutes(59));
        assert!(find(every).await.enabled && find(reminder).await.enabled);
        assert!(!find(paused).await.enabled);
        assert!(
            cron::list_runs_for_job(&pool, every, 10)
                .await
                .expect("runs")
                .is_empty()
        );

        let _ = update_config(&pool, held, None, |_| {
            Ok::<_, std::convert::Infallible>(config(true))
        })
        .await
        .expect("on");
        tokio::time::sleep(Duration::from_millis(1100)).await;
        s.tick_once().await;
        assert_eq!(
            sent(&mut held_rx).await,
            ["every", "reminder"],
            "each once, and not the paused one"
        );
        assert!(!find(reminder).await.enabled, "done");
        assert!(!find(paused).await.enabled, "still paused");
    }

    #[tokio::test]
    async fn a_policy_that_cannot_be_read_holds_jobs_without_skipping_their_time() {
        use lanting_db::repo::{roles, team_memberships, teams};
        let pool = lanting_db::connect_in_memory().await.expect("db");
        let s = make_scheduler(pool.clone()).with_multi_user(true);
        let (agent_id, job_id) = job_fixture(&pool).await;
        let owner = lanting_db::repo::agents::find_by_id(&pool, agent_id)
            .await
            .expect("find")
            .expect("agent")
            .owner_id;
        let team = teams::create(&pool, teams::NewTeam { name: "t" })
            .await
            .expect("team");
        let policy = lanting_core::Policy::default();
        let role = roles::create(
            &pool,
            roles::NewRole {
                team_id: Some(team.id),
                name: "r",
                policy: &policy,
            },
        )
        .await
        .expect("role");
        team_memberships::add(&pool, owner, team.id, role.id)
            .await
            .expect("member");
        s.registry
            .register(lanting_spawner::AgentHandle::new(agent_id, 1))
            .await;
        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        s.registry.attach(agent_id, tx).await.expect("attach");
        let due = async || {
            cron::find_by_id(&pool, job_id)
                .await
                .expect("find")
                .expect("job")
                .next_run_at
        };
        let was = due().await;

        let break_role = "UPDATE roles SET policy = 'not json' WHERE id = ?1";
        sqlx::query(break_role)
            .bind(role.id.to_string())
            .execute(&pool)
            .await
            .expect("break");
        s.tick_once().await;
        assert!(
            timeout(Duration::from_millis(300), rx.recv())
                .await
                .is_err(),
            "not run unread"
        );
        assert_eq!(due().await, was, "its time is not skipped");

        roles::set_policy(&pool, role.id, &policy)
            .await
            .expect("mend");
        s.tick_once().await;
        assert!(
            matches!(
                timeout(Duration::from_secs(5), rx.recv()).await,
                Ok(Some(GatewayToAgent::CronTick(_)))
            ),
            "run at the next tick"
        );
    }

    #[tokio::test]
    async fn a_one_shot_is_done_once_it_was_sent_and_its_run_is_one_row() {
        let pool = lanting_db::connect_in_memory().await.expect("db");
        let s = make_scheduler(pool.clone());
        let (agent_id, _) = job_fixture(&pool).await;
        let hour_ago = Utc::now() - chrono::Duration::hours(1);
        let id = cron::create(
            &pool,
            cron::NewCronJob {
                chat: None,
                agent_id,
                name: "r",
                prompt: "r",
                schedule: &Schedule::At { instant: hour_ago },
                next_run_at: hour_ago,
                wake_check: None,
                deliver: "local",
                enabled_toolsets: &[],
            },
        )
        .await
        .expect("job")
        .id;
        let job = async || {
            cron::find_by_id(&pool, id)
                .await
                .expect("find")
                .expect("job")
        };
        let done = async || cron::is_done(&pool, &job().await).await.expect("done");
        cron::set_enabled(&pool, id, false).await.expect("pause");
        assert!(!done().await, "paused, its time passed, never run");
        cron::set_enabled(&pool, id, true).await.expect("resume");

        s.registry
            .register(lanting_spawner::AgentHandle::new(agent_id, 1))
            .await;
        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        s.registry.attach(agent_id, tx).await.expect("attach");
        s.dispatch(job().await, Utc::now()).await;
        let Some(GatewayToAgent::CronTick(tick)) = rx.recv().await else {
            panic!("a cron tick");
        };
        assert!(done().await, "sent, its result not here yet");
        s.record_result(agent_id, result_for(id, &tick.run_id, "x".into()))
            .await
            .expect("result");
        let runs = cron::list_runs_for_job(&pool, id, 10).await.expect("runs");
        assert_eq!(runs.len(), 1, "{runs:?}");
        assert!(runs[0].finished_at.is_some() && runs[0].output_path.contains(&tick.run_id));
        assert!(done().await);
    }

    #[tokio::test]
    async fn cron_result_is_accepted_once_and_only_for_a_dispatched_run() {
        let pool = lanting_db::connect_in_memory().await.expect("db");
        let s = make_scheduler(pool.clone());
        let (agent_id, job_id) = job_fixture(&pool).await;
        let unsolicited = s
            .record_result(agent_id, result_for(job_id, "", "x".into()))
            .await;
        assert!(
            matches!(unsolicited, Err(CronError::NotPending(_))),
            "{unsolicited:?}"
        );

        let run_id = s.track_dispatch(agent_id, job_id);
        let other_agent = s
            .record_result(AgentId::new(), result_for(job_id, &run_id, "x".into()))
            .await;
        assert!(
            matches!(other_agent, Err(CronError::NotPending(_))),
            "{other_agent:?}"
        );

        s.record_result(agent_id, result_for(job_id, &run_id, "x".into()))
            .await
            .expect("the dispatched run is accepted");
        let duplicate = s
            .record_result(agent_id, result_for(job_id, &run_id, "x".into()))
            .await;
        assert!(
            matches!(duplicate, Err(CronError::NotPending(_))),
            "{duplicate:?}"
        );
        let runs = cron::list_runs_for_job(&pool, job_id, 10)
            .await
            .expect("runs");
        assert_eq!(runs.len(), 1, "one row per dispatched run");
    }

    #[tokio::test]
    async fn cron_result_for_an_expired_run_is_rejected() {
        let pool = lanting_db::connect_in_memory().await.expect("db");
        let s = make_scheduler(pool.clone());
        let (agent_id, job_id) = job_fixture(&pool).await;
        let run_id = s.track_dispatch(agent_id, job_id);
        if let Some(run) = s.pending_runs().get_mut(&run_id) {
            run.dispatched = Instant::now()
                .checked_sub(PENDING_RUN_TTL + Duration::from_secs(1))
                .expect("monotonic clock is old enough");
        }
        let late = s
            .record_result(agent_id, result_for(job_id, &run_id, "x".into()))
            .await;
        assert!(matches!(late, Err(CronError::ExpiredRun(_))), "{late:?}");
        let again = s
            .record_result(agent_id, result_for(job_id, &run_id, "x".into()))
            .await;
        assert!(matches!(again, Err(CronError::NotPending(_))), "{again:?}");
        assert!(
            cron::list_runs_for_job(&pool, job_id, 10)
                .await
                .expect("runs")
                .is_empty()
        );
    }

    #[tokio::test]
    async fn stored_cron_output_is_capped() {
        let pool = lanting_db::connect_in_memory().await.expect("db");
        let s = make_scheduler(pool.clone());
        let (agent_id, job_id) = job_fixture(&pool).await;
        let run_id = s.track_dispatch(agent_id, job_id);
        let output = "\u{e9}".repeat(CRON_OUTPUT_CAP);
        s.record_result(agent_id, result_for(job_id, &run_id, output))
            .await
            .expect("recorded");
        let runs = cron::list_runs_for_job(&pool, job_id, 10)
            .await
            .expect("runs");
        let stored = std::fs::read(&runs[0].output_path).expect("output file");
        assert!(stored.len() <= CRON_OUTPUT_CAP, "{} bytes", stored.len());
        assert!(stored.len() > CRON_OUTPUT_CAP - 4);
        assert!(String::from_utf8(stored).is_ok(), "cut on a char boundary");
    }
}
