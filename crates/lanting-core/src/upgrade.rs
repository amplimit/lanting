//! An update or a backup started from the dashboard, as it goes (issue
//! #501): `lanting update --from-dashboard` and `lanting backup
//! --from-dashboard` write it to [`state_path`] as they run, and the gateway
//! reads it there to show it. Only the types and what follows from them are
//! here; reading and writing the file is theirs.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// The format of [`State`].
pub const STATE_FORMAT: u32 = 1;

/// The lines of output a [`State`] keeps, the last.
pub const LOG_LINES: usize = 50;

/// The directory, in the gateway's data directory (where its database is),
/// that the state of a run is kept in.
pub const STATE_DIR: &str = "update";

/// Where the state of the latest run is, for the gateway whose data
/// directory is `data_dir`.
#[must_use]
pub fn state_path(data_dir: &Path) -> PathBuf {
    data_dir.join(STATE_DIR).join("state.json")
}

/// What a run does.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Op {
    /// `lanting update`: a backup, the new release, then the adapters.
    Update,
    /// `lanting backup`: a backup alone.
    Backup,
    /// Something a later release does.
    #[default]
    #[serde(other)]
    Unknown,
}

/// How a run ended, or that it has not.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Running,
    Succeeded,
    Failed,
    /// The new release did not start, and the one before runs again.
    RolledBack,
    #[default]
    #[serde(other)]
    Unknown,
}

impl Outcome {
    /// Whether the run has ended this way: it changes no more.
    #[must_use]
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Succeeded | Self::Failed | Self::RolledBack)
    }
}

/// A step of a run, in the order an update takes them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepId {
    /// What is checked before anything changes: the settings, the release
    /// asked for, the space on disk.
    Preflight,
    Download,
    /// The download checked against the release's checksum and unpacked.
    Verify,
    Backup,
    /// Older backups removed.
    Prune,
    /// The new binaries put in place.
    Install,
    /// The gateway restarted on them.
    Restart,
    /// The gateway waited for, to answer as the new release.
    Wait,
    /// The old binaries put back, and the gateway restarted on them.
    Rollback,
    /// The channel adapters updated.
    Adapters,
    Done,
    #[default]
    #[serde(other)]
    Unknown,
}

/// Where a step is.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepStatus {
    Running,
    Done,
    Failed,
    Skipped,
    #[default]
    #[serde(other)]
    Unknown,
}

/// A step taken, or being taken.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Step {
    pub id: StepId,
    pub status: StepStatus,
    /// RFC 3339, as are all the times here.
    pub started_at: Option<String>,
    pub finished_at: Option<String>,
    /// What came of it, in a line.
    pub detail: Option<String>,
}

/// The backup a run made.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Backup {
    pub path: String,
    pub bytes: u64,
    pub agents: usize,
    /// What is not in it, and why.
    pub incomplete: Vec<String>,
    /// The older backups removed after it.
    pub pruned: Vec<String>,
    /// None was removed, as this one is incomplete: each older one may hold
    /// what it does not.
    pub kept_all_because_incomplete: bool,
}

/// What became of a component in an update, as `lanting update --check
/// --json` says it of each: a word that stays as it is.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ComponentStatus {
    /// A newer release is out (a check).
    Newer,
    /// It runs the latest release, or the one asked for is not newer.
    Current,
    /// Put in place and restarted on it.
    Updated,
    /// Put in place, with nothing of it running to restart.
    Installed,
    /// Left as it is: `skip = true`, its binary not there, no repository or
    /// release for it, or a release that needs a newer gateway.
    Skipped,
    /// It could not be checked or updated.
    Failed,
    /// Found, but not one `lanting update` updates until it is listed.
    NotManaged,
    /// A pack: updated by its own `setup.sh`, not by `lanting update`.
    NotUpdated,
    /// The list of components could not be read (a check).
    NotRead,
    /// A unit of an adapter left as it is, as what it runs cannot be told or
    /// is not that adapter's binary.
    LeftAlone,
    #[default]
    #[serde(other)]
    Unknown,
}

/// A component as an update left it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Component {
    pub component: String,
    /// The version it was, if it had one.
    pub from: Option<String>,
    /// The release looked at, as its tag.
    pub to: Option<String>,
    pub status: ComponentStatus,
    /// What was done, as the table of `lanting update` says it.
    pub result: String,
}

/// A run as it is now: written whole each time it changes.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct State {
    pub format: u32,
    /// The dashboard's id for the run.
    pub run_id: String,
    pub op: Op,
    /// The user who started it, by id.
    pub started_by: Option<String>,
    pub started_at: String,
    /// When it was last written: while it runs, at least as often as it
    /// does something.
    pub updated_at: String,
    /// The version the gateway was, and the release asked for (a tag), for
    /// an update.
    pub from: Option<String>,
    pub to: Option<String>,
    pub outcome: Outcome,
    /// The gateway runs the release asked for, put in place by this run:
    /// so with an update that failed after (an adapter's), the gateway's
    /// part of it is done.
    pub gateway_updated: bool,
    /// The step it is at; where it stopped, when it failed.
    pub step: StepId,
    pub steps: Vec<Step>,
    pub backup: Option<Backup>,
    pub components: Vec<Component>,
    /// Why it failed.
    pub error: Option<String>,
    /// The process that runs it.
    pub pid: u32,
    /// The last [`LOG_LINES`] lines it said.
    pub log: Vec<String>,
}

impl State {
    /// Run `run_id` doing `op`, started by `started_by` at `now`, in process
    /// `pid`: running, at [`StepId::Preflight`].
    #[must_use]
    pub fn new(run_id: &str, op: Op, started_by: Option<&str>, now: &str, pid: u32) -> Self {
        let mut state = Self {
            format: STATE_FORMAT,
            run_id: run_id.to_string(),
            op,
            started_by: started_by.map(str::to_string),
            started_at: now.to_string(),
            updated_at: now.to_string(),
            outcome: Outcome::Running,
            pid,
            ..Self::default()
        };
        state.start_step(StepId::Preflight, now);
        state
    }

    /// Whether the run has ended: it changes no more.
    #[must_use]
    pub fn is_terminal(&self) -> bool {
        self.outcome.is_terminal()
    }

    /// Whether the run stopped without saying how it ended (it was killed,
    /// or the machine stopped), given whether its process runs still
    /// (`running`). Whoever asks finds that out: `pid` alive, holding the
    /// update's lock.
    #[must_use]
    pub fn interrupted(&self, running: bool) -> bool {
        !self.is_terminal() && !running
    }

    /// Start step `id` at `now`; one that runs still is done.
    pub fn start_step(&mut self, id: StepId, now: &str) {
        self.end_step(StepStatus::Done, now, None);
        self.step = id;
        self.steps.push(Step {
            id,
            status: StepStatus::Running,
            started_at: Some(now.to_string()),
            ..Step::default()
        });
        self.updated_at = now.to_string();
    }

    /// End the step that runs, if one does, as `status` at `now`, with what
    /// came of it.
    pub fn end_step(&mut self, status: StepStatus, now: &str, detail: Option<String>) {
        if let Some(step) = self
            .steps
            .last_mut()
            .filter(|s| s.status == StepStatus::Running)
        {
            step.status = status;
            step.finished_at = Some(now.to_string());
            if detail.is_some() {
                step.detail = detail;
            }
            self.updated_at = now.to_string();
        }
    }

    /// Note step `id`, not taken, and why.
    pub fn skip_step(&mut self, id: StepId, now: &str, detail: &str) {
        self.end_step(StepStatus::Done, now, None);
        self.steps.push(Step {
            id,
            status: StepStatus::Skipped,
            started_at: Some(now.to_string()),
            finished_at: Some(now.to_string()),
            detail: Some(detail.to_string()),
        });
        self.updated_at = now.to_string();
    }

    /// End the run at `now` as `outcome`; a run that failed says why in
    /// `error`, and the step it was at failed: the one that runs, or with
    /// none running (it failed between steps), the last taken.
    pub fn finish(&mut self, outcome: Outcome, now: &str, error: Option<String>) {
        if outcome == Outcome::Succeeded {
            self.end_step(StepStatus::Done, now, None);
        } else if self
            .steps
            .last()
            .is_some_and(|s| s.status == StepStatus::Running)
        {
            self.end_step(StepStatus::Failed, now, None);
        } else if let Some(last) = self
            .steps
            .iter_mut()
            .rev()
            .find(|s| s.status != StepStatus::Skipped)
        {
            last.status = StepStatus::Failed;
            last.finished_at.get_or_insert_with(|| now.to_string());
            self.step = last.id;
        }
        if outcome == Outcome::Succeeded {
            self.step = StepId::Done;
        }
        self.outcome = outcome;
        self.error = error;
        self.updated_at = now.to_string();
    }

    /// Add `line` to the log, keeping the last [`LOG_LINES`].
    pub fn push_log(&mut self, line: &str) {
        self.log.push(line.to_string());
        if self.log.len() > LOG_LINES {
            let over = self.log.len() - LOG_LINES;
            self.log.drain(..over);
        }
    }
}

/// The state `text` holds, as this release reads it: `None` for one of a
/// format it does not know, or not a state at all.
#[must_use]
pub fn read_state(text: &str) -> Option<State> {
    #[derive(Deserialize)]
    struct Format {
        format: u32,
    }
    let Format { format } = serde_json::from_str(text).ok()?;
    if format != STATE_FORMAT {
        return None;
    }
    serde_json::from_str(text).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_run_goes_step_by_step() {
        let mut state = State::new("r1", Op::Update, Some("u1"), "t0", 42);
        assert_eq!(state.outcome, Outcome::Running);
        assert_eq!(state.step, StepId::Preflight);
        assert!(!state.is_terminal());
        assert!(!state.interrupted(true));
        assert!(state.interrupted(false), "not running, and not ended");
        state.start_step(StepId::Download, "t1");
        state.skip_step(StepId::Backup, "t2", "--no-backup");
        state.start_step(StepId::Install, "t3");
        state.end_step(StepStatus::Done, "t4", Some("put in place".into()));
        state.start_step(StepId::Restart, "t5");
        state.finish(Outcome::Failed, "t6", Some("it did not start".into()));
        let steps: Vec<(StepId, StepStatus)> =
            state.steps.iter().map(|s| (s.id, s.status)).collect();
        assert_eq!(
            steps,
            [
                (StepId::Preflight, StepStatus::Done),
                (StepId::Download, StepStatus::Done),
                (StepId::Backup, StepStatus::Skipped),
                (StepId::Install, StepStatus::Done),
                (StepId::Restart, StepStatus::Failed),
            ]
        );
        assert_eq!(state.steps[0].finished_at.as_deref(), Some("t1"));
        assert_eq!(state.steps[3].detail.as_deref(), Some("put in place"));
        assert_eq!(state.step, StepId::Restart, "where it stopped");
        assert!(state.is_terminal());
        assert!(!state.interrupted(false));
        assert_eq!(state.updated_at, "t6");

        // Failing between steps fails the last one taken, not one skipped.
        let mut between = State::new("r3", Op::Backup, None, "t0", 1);
        between.start_step(StepId::Backup, "t1");
        between.end_step(StepStatus::Done, "t2", None);
        between.skip_step(StepId::Prune, "t3", "incomplete");
        between.finish(Outcome::Failed, "t4", Some("incomplete".into()));
        assert_eq!(between.step, StepId::Backup);
        assert_eq!(between.steps[1].status, StepStatus::Failed);
        assert_eq!(between.steps[2].status, StepStatus::Skipped);

        let mut done = State::new("r2", Op::Backup, None, "t0", 1);
        done.finish(Outcome::Succeeded, "t1", None);
        assert_eq!(done.step, StepId::Done);
        assert_eq!(done.steps[0].status, StepStatus::Done);
        assert!(Outcome::RolledBack.is_terminal());
        assert!(!Outcome::Unknown.is_terminal());
    }

    #[test]
    fn the_log_keeps_its_last_lines() {
        let mut state = State::default();
        for i in 0..LOG_LINES + 7 {
            state.push_log(&format!("line {i}"));
        }
        assert_eq!(state.log.len(), LOG_LINES);
        assert_eq!(state.log[0], "line 7");
        assert_eq!(state.log[LOG_LINES - 1], format!("line {}", LOG_LINES + 6));
    }

    #[test]
    fn a_state_reads_as_written() {
        let mut state = State::new("r1", Op::Update, Some("u1"), "t0", 42);
        state.from = Some("0.4.1".into());
        state.to = Some("v0.4.2".into());
        state.backup = Some(Backup {
            path: "/root/lanting-backup-before-v0.4.2-20261219-101500.tar.gz".into(),
            bytes: 1024,
            agents: 2,
            incomplete: vec![],
            pruned: vec!["/root/lanting-backup-20261201-000000.tar.gz".into()],
            kept_all_because_incomplete: false,
        });
        state.components = vec![Component {
            component: "gateway".into(),
            from: Some("0.4.1".into()),
            to: Some("v0.4.2".into()),
            status: ComponentStatus::Updated,
            result: "updated".into(),
        }];
        state.push_log("Downloading Lanting v0.4.2");
        let text = serde_json::to_string(&state).unwrap();
        assert_eq!(read_state(&text), Some(state.clone()));
        let json: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(json["format"], 1);
        assert_eq!(json["op"], "update");
        assert_eq!(json["outcome"], "running");
        assert_eq!(json["step"], "preflight");
        assert_eq!(json["steps"][0]["status"], "running");
        assert_eq!(json["components"][0]["status"], "updated");
        assert_eq!(json["backup"]["kept_all_because_incomplete"], false);
        assert_eq!(json["gateway_updated"], false);
        assert_eq!(
            serde_json::to_value(Outcome::RolledBack).unwrap(),
            "rolled_back"
        );
        assert_eq!(
            serde_json::to_value(ComponentStatus::NotManaged).unwrap(),
            "not_managed"
        );
    }

    #[test]
    fn what_is_missing_or_unknown_has_a_default() {
        let state = read_state(
            r#"{"format": 1, "run_id": "r1", "op": "restore", "outcome": "paused",
                "step": "reticulate", "pid": 7,
                "steps": [{"id": "download", "status": "waiting", "extra": 1}],
                "components": [{"component": "gateway", "status": "renamed"}],
                "later": true}"#,
        )
        .expect("read");
        assert_eq!(state.op, Op::Unknown);
        assert_eq!(state.outcome, Outcome::Unknown);
        assert_eq!(state.step, StepId::Unknown);
        assert_eq!(state.steps[0].id, StepId::Download);
        assert_eq!(state.steps[0].status, StepStatus::Unknown);
        assert_eq!(state.components[0].status, ComponentStatus::Unknown);
        assert_eq!(state.components[0].from, None);
        assert_eq!(state.backup, None);
        assert!(state.log.is_empty());
        assert_eq!(state.started_by, None);
        assert_eq!(state.pid, 7);
        assert_eq!(read_state(r#"{"format": 2, "run_id": "r1"}"#), None);
        assert_eq!(read_state(r#"{"run_id": "r1"}"#), None);
        assert_eq!(read_state("not json"), None);
        assert_eq!(
            state_path(Path::new("/root/.local/share/lanting")),
            Path::new("/root/.local/share/lanting/update/state.json")
        );
    }
}
