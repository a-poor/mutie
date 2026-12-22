//! Execution events feed persistence and presentation. Only compact, replaceable
//! snapshots cross into the renderer; command output stays with the report writer.
use std::{
    collections::{BTreeMap, VecDeque},
    path::PathBuf,
    time::{Duration, Instant},
};

use anyhow::Result;
use serde_json::json;
use tokio::sync::watch;

use crate::{
    cancellation::{Cancellation, Interrupted},
    command::CommandOutput,
    config::RunConfig,
    json_output::JsonOutput,
    mutation::Mutation,
    report::{
        ExecutionState, MutationResult, Outcome, PolicyEvaluation, RunPlan, RunStatus, Summary,
    },
    saved_report::SavedReport,
    workspace_metrics::{WorkspaceKind, WorkspaceMeasurement, WorkspaceMetrics},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    Snapshot,
    Baseline,
    Discovery,
    Inventory,
    Mutations,
}

impl Phase {
    pub fn name(self) -> &'static str {
        match self {
            Self::Snapshot => "snapshot",
            Self::Baseline => "baseline",
            Self::Discovery => "discovery",
            Self::Inventory => "inventory",
            Self::Mutations => "mutations",
        }
    }
}

pub enum RunEvent<'a> {
    Phase(Phase),
    RustScope(&'a crate::rust::ExecutionScope),
    VitestScope(&'a crate::vitest::ExecutionScope),
    NodeScope(&'a crate::node::ExecutionScope),
    BunScope(&'a crate::bun::ExecutionScope),
    PythonScope(&'a crate::python::ExecutionScope),
    Command {
        phase: Phase,
        output: &'a CommandOutput,
    },
    Plan(&'a RunPlan<'a>),
    Started {
        id: usize,
        worker: usize,
        mutation: &'a Mutation,
    },
    Finished {
        worker: usize,
        result: &'a MutationResult,
    },
    Progress(WorkerProgress),
    /// IDs the time limit left unstarted, reported once when the workers are done.
    NotChecked(&'a [usize]),
    Workspace {
        kind: WorkspaceKind,
        measurement: &'a WorkspaceMeasurement,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WorkerPhase {
    Preparing,
    Running,
    Building,
    Testing,
}

impl WorkerPhase {
    pub fn name(self) -> &'static str {
        match self {
            Self::Preparing => "preparing",
            Self::Running => "running",
            Self::Building => "building",
            Self::Testing => "testing",
        }
    }
}

impl From<crate::command::TestPhase> for WorkerPhase {
    fn from(phase: crate::command::TestPhase) -> Self {
        match phase {
            crate::command::TestPhase::Running => Self::Running,
            crate::command::TestPhase::Building => Self::Building,
            crate::command::TestPhase::Testing => Self::Testing,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct WorkerProgress {
    pub worker: usize,
    pub id: usize,
    pub phase: WorkerPhase,
}

#[derive(Clone, Debug)]
pub struct ActiveWorker {
    pub id: usize,
    pub description: String,
    pub started: Instant,
    pub phase: WorkerPhase,
}

#[derive(Clone, Debug)]
pub struct RecentResult {
    pub id: usize,
    pub description: String,
    pub outcome: Option<Outcome>,
    pub elapsed: Option<Duration>,
}

const RECENT_LIMIT: usize = 256;

#[derive(Clone, Debug)]
pub struct RunState {
    pub started: Instant,
    pub phase: Phase,
    pub status: RunStatus,
    pub total: Option<usize>,
    pub workers: usize,
    pub summary: Summary,
    pub interrupted: usize,
    pub active: BTreeMap<usize, ActiveWorker>,
    pub recent: VecDeque<RecentResult>,
    pub workspace_metrics: WorkspaceMetrics,
}

impl Default for RunState {
    fn default() -> Self {
        Self {
            started: Instant::now(),
            phase: Phase::Snapshot,
            status: RunStatus::Running,
            total: None,
            workers: 0,
            summary: Summary::default(),
            interrupted: 0,
            active: BTreeMap::new(),
            recent: VecDeque::new(),
            workspace_metrics: WorkspaceMetrics::default(),
        }
    }
}

impl RunState {
    fn apply(&mut self, event: &RunEvent<'_>) {
        match event {
            RunEvent::Phase(phase) => self.phase = *phase,
            RunEvent::Command { .. } => {}
            RunEvent::Workspace { kind, measurement } => {
                self.workspace_metrics.record(*kind, measurement)
            }
            RunEvent::Plan(plan) => {
                self.total = Some(plan.mutations.len());
                // Keep configured worker slots stable before and after discovery.
                self.workers = self.workers.max(plan.workers);
            }
            RunEvent::Started {
                id,
                worker,
                mutation,
            } => {
                self.active.insert(
                    *worker,
                    ActiveWorker {
                        id: *id,
                        description: mutation.description(),
                        started: Instant::now(),
                        phase: WorkerPhase::Preparing,
                    },
                );
            }
            RunEvent::Progress(progress) => {
                if let Some(active) = self.active.get_mut(&progress.worker)
                    && active.id == progress.id
                {
                    active.phase = progress.phase;
                }
            }
            RunEvent::RustScope(_)
            | RunEvent::VitestScope(_)
            | RunEvent::NodeScope(_)
            | RunEvent::BunScope(_)
            | RunEvent::PythonScope(_) => {}
            RunEvent::Finished { worker, result } => {
                self.active.remove(worker);
                self.summary.record(result);
                if result.state == ExecutionState::Interrupted {
                    self.interrupted += 1;
                }
                self.recent.push_back(RecentResult {
                    id: result.id,
                    description: result.mutation.description(),
                    outcome: result.outcome,
                    elapsed: result.output.as_ref().map(|o| o.elapsed),
                });
                // All results are persisted; only the recent display is bounded.
                if self.recent.len() > RECENT_LIMIT {
                    self.recent.pop_front();
                }
            }
            RunEvent::NotChecked(ids) => self.summary.not_checked += ids.len(),
        }
    }

    pub fn pending(&self) -> usize {
        self.total
            .unwrap_or(0)
            .saturating_sub(self.summary.total() + self.interrupted + self.active.len())
    }

    fn finish(&mut self, error: Option<&anyhow::Error>) {
        self.status = match error {
            Some(error) if error.is::<Interrupted>() => RunStatus::Interrupted,
            Some(_) => RunStatus::Failed,
            None => RunStatus::Completed,
        };
        self.interrupted += self.active.len();
        self.active.clear();
    }
}

pub struct Coordinator {
    saved: Option<SavedReport>,
    pub report_finished: bool,
    pub state: RunState,
    updates: watch::Sender<RunState>,
    interactive: bool,
    silent: bool,
    json: Option<JsonOutput>,
    verbose: bool,
    lang: crate::cli::Lang,
}

impl Coordinator {
    pub fn new(config: &RunConfig, interactive: bool) -> Result<(Self, watch::Receiver<RunState>)> {
        let saved = if config.list || config.check {
            None
        } else {
            Some(SavedReport::create(config)?)
        };
        if !config.json
            && let Some(report) = &saved
        {
            println!("Saving report to {}", report.path().display());
        }
        let state = RunState {
            workers: config.jobs.get(),
            ..RunState::default()
        };
        let (updates, receiver) = watch::channel(state.clone());
        let json =
            (config.json && !config.list && !config.check).then(|| JsonOutput::new(state.started));
        Ok((
            Self {
                saved,
                report_finished: false,
                state,
                updates,
                interactive,
                silent: config.json,
                json,
                verbose: config.verbose,
                lang: config.lang,
            },
            receiver,
        ))
    }

    pub fn report_path(&self) -> Option<PathBuf> {
        self.saved.as_ref().map(|r| r.path().to_owned())
    }

    pub fn is_json(&self) -> bool {
        self.json.is_some()
    }

    pub fn started(&mut self, config: &RunConfig) -> Result<()> {
        if !self.is_json() {
            return Ok(());
        }
        let event = json!({"event":"run_started", "language":config.lang,
            "project":config.module_root, "report":self.report_path(), "rerun":config.rerun});
        if let Some(stream) = &mut self.json {
            stream.emit(event)?;
        }
        Ok(())
    }

    pub fn exit_code(&self, failed: bool) -> u8 {
        if failed {
            1
        } else if self.policy().is_some_and(PolicyEvaluation::failed)
            || self
                .score_policy()
                .is_some_and(crate::score::ScorePolicy::failed)
        {
            3
        } else {
            0
        }
    }

    pub fn policy(&self) -> Option<&PolicyEvaluation> {
        self.saved.as_ref().map(SavedReport::policy)
    }

    pub fn score(&self) -> Option<&crate::score::MutationScore> {
        self.saved.as_ref().map(SavedReport::score)
    }

    pub fn score_policy(&self) -> Option<&crate::score::ScorePolicy> {
        self.saved.as_ref().map(SavedReport::score_policy)
    }

    pub fn line(&self, line: impl std::fmt::Display) {
        if !self.interactive && !self.silent {
            println!("{line}");
        }
    }

    pub fn use_plain_output(&mut self) {
        self.interactive = false;
    }

    pub fn emit(&mut self, event: RunEvent<'_>, cancellation: &Cancellation) -> Result<()> {
        self.state.apply(&event);
        self.updates.send_replace(self.state.clone());
        if let Some(report) = &mut self.saved {
            match &event {
                RunEvent::Phase(phase) => report.phase(phase.name())?,
                RunEvent::RustScope(scope) => report.rust_scope(scope)?,
                RunEvent::VitestScope(scope) => report.vitest_scope(scope)?,
                RunEvent::NodeScope(scope) => report.node_scope(scope)?,
                RunEvent::BunScope(scope) => report.bun_scope(scope)?,
                RunEvent::PythonScope(scope) => report.python_scope(scope)?,
                RunEvent::Command { phase, output } => report.command(phase.name(), output)?,
                RunEvent::Plan(plan) => report.plan(plan, cancellation)?,
                RunEvent::Started { id, worker, .. } => report.started(*id, *worker)?,
                RunEvent::Finished { result, .. } => report.record(result)?,
                RunEvent::NotChecked(ids) => report.not_checked(ids)?,
                RunEvent::Progress(_) => {} // Transient phases never change persisted outcomes.
                // Include metrics in the next normal checkpoint without extra report writes.
                RunEvent::Workspace { .. } => {
                    report.workspace_metrics(&self.state.workspace_metrics)
                }
            }
        }
        if let Some(stream) = &mut self.json {
            match &event {
                RunEvent::Phase(phase) => {
                    stream.emit(json!({"event":"phase", "phase":phase.name()}))?
                }
                RunEvent::Command { phase, output } => {
                    let mut event = json!({"event":"command_finished", "phase":phase.name(),
                        "duration_seconds":output.elapsed.as_secs_f64(), "exit_code":output.status.code(),
                        "timed_out":output.timed_out, "interrupted":output.interrupted,
                        "capture_error":output.capture_error});
                    if self.verbose {
                        event["output"] = crate::command::text(output)?.into();
                    }
                    stream.emit(event)?;
                }
                RunEvent::Plan(plan) => {
                    stream.emit(
                        json!({"event":"plan", "total":plan.mutations.len(), "workers":plan.workers,
                        "timeout_seconds":plan.timeout.as_secs_f64()}),
                    )?;
                    for (index, mutation) in plan.mutations.iter().enumerate() {
                        let mut event = crate::mutation::preview_json(index + 1, mutation);
                        event["event"] = "mutation".into();
                        if let Some(rerun) = plan.rerun {
                            event["source_id"] = rerun.mutations[index].source_id.into();
                        }
                        stream.emit(event)?;
                    }
                }
                RunEvent::Started { id, worker, .. } => {
                    stream.emit(json!({"event":"mutation_started", "id":id, "worker":worker}))?
                }
                RunEvent::Progress(progress)
                    if self
                        .state
                        .active
                        .get(&progress.worker)
                        .is_some_and(|active| active.id == progress.id) =>
                {
                    stream.emit(json!({"event":"mutation_phase", "id":progress.id,
                    "worker":progress.worker, "phase":progress.phase.name()}))?
                }
                RunEvent::Finished { worker, result } => {
                    let mut event = json!({"event":"mutation_finished", "id":result.id, "worker":worker,
                        "state":result.state, "outcome":result.outcome, "error":result.error,
                        "duration_seconds":result.output.as_ref().map(|o| o.elapsed.as_secs_f64())});
                    if self.verbose
                        && let Some(output) = &result.output
                    {
                        event["output"] = crate::command::text(output)?.into();
                    }
                    stream.emit(event)?;
                }
                RunEvent::NotChecked(ids) => {
                    for id in *ids {
                        stream.emit(json!({"event":"mutation_finished", "id":id, "worker":null,
                            "state":ExecutionState::NotChecked, "outcome":null, "error":null,
                            "duration_seconds":null}))?;
                    }
                }
                _ => {}
            }
        }
        if !self.interactive && !self.silent {
            match event {
                RunEvent::Phase(Phase::Baseline) => {
                    self.line(if self.lang == crate::cli::Lang::Vitest {
                        "Running baseline: Vitest (fresh isolated copy, full suite)"
                    } else if self.lang == crate::cli::Lang::Bun {
                        "Running baseline: Bun test runner (fresh isolated copy, serial full suite)"
                    } else if self.lang == crate::cli::Lang::Node {
                        "Running baseline: Node test runner (fresh isolated copy, serial full suite)"
                    } else if self.lang == crate::cli::Lang::Python {
                        "Running baseline: pytest (fresh isolated copy, serial full suite)"
                    } else if self.lang == crate::cli::Lang::Rust {
                        "Running baseline: cargo test --locked --tests (fresh build artifacts)"
                    } else {
                        "Running baseline: go test ./... (test caching disabled)"
                    })
                }
                RunEvent::Command {
                    phase: Phase::Baseline,
                    output,
                } if crate::command::classify(output).ok()
                    == Some(crate::report::Outcome::Missed) =>
                {
                    self.line(format!(
                        "Baseline passed in {:.2}s",
                        output.elapsed.as_secs_f64()
                    ));
                    if self.verbose {
                        print!("{}", crate::command::text(output)?);
                    }
                }
                RunEvent::Finished { result, .. } => {
                    let outcome = result
                        .outcome
                        .map(|o| o.to_string())
                        .unwrap_or_else(|| "interrupted".into());
                    let duration = result
                        .output
                        .as_ref()
                        .map(|o| format!(" ({:.2}s)", o.elapsed.as_secs_f64()))
                        .unwrap_or_default();
                    self.line(format!(
                        "[{}/{}] {}: {}{}",
                        self.state.summary.total(),
                        self.state.total.unwrap_or(0),
                        outcome,
                        result.mutation.description(),
                        duration
                    ));
                    if self.verbose
                        && let Some(output) = &result.output
                    {
                        let text = crate::command::text(output)?;
                        if !text.is_empty() {
                            self.line(text.trim_end());
                        }
                    }
                }
                RunEvent::NotChecked(ids) => self.line(format!(
                    "Time limit reached: {} of {} mutations not checked",
                    ids.len(),
                    self.state.total.unwrap_or(0)
                )),
                _ => {}
            }
        }
        Ok(())
    }

    pub fn finish(&mut self, mut result: Result<()>) -> Result<()> {
        if let Some(report) = &mut self.saved {
            match report.finish(result.as_ref().err()) {
                Ok(()) => self.report_finished = true,
                Err(save_error) => {
                    result = Err(match result {
                        Err(run_error) => run_error
                            .context(format!("could not finish saved report: {save_error:#}")),
                        Ok(()) => save_error.context("finishing saved report"),
                    });
                }
            }
        }
        self.state.finish(result.as_ref().err());
        self.updates.send_replace(self.state.clone());
        if self.is_json() {
            let event = json!({"event":"summary", "status":self.state.status,
                "total":self.state.total,
                "completed":self.state.summary.total() - self.state.summary.not_checked,
                "not_checked":self.state.summary.not_checked,
                "interrupted":self.state.interrupted, "pending":self.state.pending(),
                "outcomes":self.state.summary, "score":self.score().filter(|_| self.report_finished),
                "policy":self.policy().filter(|_| self.report_finished), "score_policy":self.score_policy().filter(|_| self.report_finished),
                "report":self.report_path(), "report_finalized":self.report_finished,
                "exit_code":self.exit_code(result.is_err()),
                "error":result.as_ref().err().map(|e| format!("{e:#}"))});
            if let Err(error) = self.json.as_mut().unwrap().emit(event) {
                result = Err(match result {
                    Err(previous) => {
                        previous.context(format!("writing final JSON summary: {error:#}"))
                    }
                    Ok(()) => error,
                });
            }
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        cli::Cli,
        mutation::{self, Scope},
        workspace_metrics::{CopyCounts, OperationStatus},
    };
    use clap::Parser;
    use std::fs;

    #[test]
    fn events_keep_reports_and_coalesced_state_consistent_through_interruption() -> Result<()> {
        let root = tempfile::tempdir()?;
        fs::write(root.path().join("go.mod"), "module example.com/test\n")?;
        fs::write(
            root.path().join("a.go"),
            "package p\nvar a = true\nvar b = false\nvar c = true\nvar d = false\n",
        )?;
        let mutations =
            mutation::discover(root.path(), vec!["a.go".into()], &Scope::new(&[], &[])?)?;
        let config = RunConfig::resolve_from(Cli::parse_from(["mutie", "run"]), root.path())?;
        let (mut coordinator, updates) = Coordinator::new(&config, true)?;
        let cancellation = Cancellation::default();
        coordinator.emit(
            RunEvent::Plan(&RunPlan {
                mutations: &mutations,
                test_packages: &vec![vec!["./...".into()]; mutations.len()],
                workers: 2,
                timeout: Duration::from_secs(10),
                rerun: None,
                dismissals: &crate::dismissals::DismissalSnapshot::default(),
            }),
            &cancellation,
        )?;
        coordinator.emit(RunEvent::Phase(Phase::Mutations), &cancellation)?;
        for (id, worker) in [(1, 1), (2, 2)] {
            coordinator.emit(
                RunEvent::Started {
                    id,
                    worker,
                    mutation: &mutations[id - 1],
                },
                &cancellation,
            )?;
        }
        let report_before_progress =
            fs::read(coordinator.report_path().unwrap().join("outcomes.json"))?;
        coordinator.emit(
            RunEvent::Progress(WorkerProgress {
                worker: 2,
                id: 2,
                phase: WorkerPhase::Testing,
            }),
            &cancellation,
        )?;
        assert_eq!(updates.borrow().active[&2].phase, WorkerPhase::Testing);
        assert_eq!(
            fs::read(coordinator.report_path().unwrap().join("outcomes.json"))?,
            report_before_progress
        );
        let metadata_path = coordinator.report_path().unwrap().join("run.json");
        let metadata_before_measurement = fs::read(&metadata_path)?;
        coordinator.emit(
            RunEvent::Workspace {
                kind: WorkspaceKind::WorkerReset,
                measurement: &WorkspaceMeasurement {
                    duration_seconds: 0.25,
                    status: OperationStatus::Interrupted,
                    copies: CopyCounts {
                        reflink_files: 2,
                        copied_files: 1,
                        copied_bytes: 3,
                    },
                    temporary_root: Some(root.path().to_owned()),
                },
            },
            &cancellation,
        )?;
        assert_eq!(
            updates.borrow().workspace_metrics.worker_reset.interrupted,
            1
        );
        // Measurements join normal checkpoints instead of causing extra report writes.
        assert_eq!(fs::read(&metadata_path)?, metadata_before_measurement);
        assert_eq!(
            fs::read(coordinator.report_path().unwrap().join("outcomes.json"))?,
            report_before_progress
        );
        for (id, worker, state, outcome) in [
            (2, 2, ExecutionState::Completed, Some(Outcome::Missed)),
            (1, 1, ExecutionState::Interrupted, None),
        ] {
            coordinator.emit(
                RunEvent::Finished {
                    worker,
                    result: &MutationResult {
                        id,
                        mutation: mutations[id - 1].clone(),
                        state,
                        outcome,
                        output: None,
                        error: None,
                    },
                },
                &cancellation,
            )?;
        }
        assert!(coordinator.finish(Err(Interrupted.into())).is_err());
        let state = updates.borrow();
        assert_eq!(state.status, RunStatus::Interrupted);
        assert_eq!(state.phase, Phase::Mutations);
        assert_eq!(state.summary.missed, 1);
        assert_eq!(state.interrupted, 1);
        assert_eq!(state.pending(), 2);
        assert!(state.active.is_empty());
        assert_eq!(state.recent[0].description, mutations[1].description());
        assert_eq!(state.recent[1].description, mutations[0].description());
        let outcomes: serde_json::Value = serde_json::from_slice(&fs::read(
            coordinator.report_path().unwrap().join("outcomes.json"),
        )?)?;
        assert_eq!(outcomes["summary"], serde_json::to_value(&state.summary)?);
        assert_eq!(outcomes["mutations"][0]["state"], "interrupted");
        assert_eq!(outcomes["mutations"][1]["state"], "completed");
        assert_eq!(outcomes["mutations"][2]["state"], "pending");
        let metadata: serde_json::Value = serde_json::from_slice(&fs::read(metadata_path)?)?;
        assert_eq!(metadata["checkpoint"], outcomes["checkpoint"]);
        assert_eq!(
            metadata["workspace_metrics"],
            serde_json::to_value(&state.workspace_metrics)?
        );
        Ok(())
    }

    #[test]
    fn progress_is_scoped_to_the_current_job_and_does_not_reset_elapsed_time() -> Result<()> {
        let root = tempfile::tempdir()?;
        fs::write(root.path().join("a.go"), "package p\nvar a = true\n")?;
        let mutations =
            mutation::discover(root.path(), vec!["a.go".into()], &Scope::new(&[], &[])?)?;
        let mut state = RunState {
            workers: 2,
            total: Some(2),
            ..RunState::default()
        };
        state.apply(&RunEvent::Started {
            id: 1,
            worker: 1,
            mutation: &mutations[0],
        });
        let started = state.active[&1].started;
        assert_eq!(state.active[&1].phase, WorkerPhase::Preparing);
        for phase in [
            WorkerPhase::Running,
            WorkerPhase::Building,
            WorkerPhase::Testing,
        ] {
            state.apply(&RunEvent::Progress(WorkerProgress {
                worker: 1,
                id: 1,
                phase,
            }));
            assert_eq!(state.active[&1].phase, phase);
            assert_eq!(state.active[&1].started, started);
            assert_eq!(state.pending(), 1);
            assert_eq!(state.summary.total(), 0);
        }
        state.apply(&RunEvent::Finished {
            worker: 1,
            result: &MutationResult {
                id: 1,
                mutation: mutations[0].clone(),
                state: ExecutionState::Completed,
                outcome: Some(Outcome::Missed),
                output: None,
                error: None,
            },
        });
        let late = RunEvent::Progress(WorkerProgress {
            worker: 1,
            id: 1,
            phase: WorkerPhase::Testing,
        });
        state.apply(&late);
        assert!(state.active.is_empty());
        state.apply(&RunEvent::Started {
            id: 2,
            worker: 1,
            mutation: &mutations[0],
        });
        state.apply(&late);
        assert_eq!(state.active[&1].phase, WorkerPhase::Preparing);
        assert_eq!(state.summary.missed, 1);
        assert_eq!(state.pending(), 0);
        state.finish(Some(&Interrupted.into()));
        state.apply(&RunEvent::Progress(WorkerProgress {
            worker: 1,
            id: 2,
            phase: WorkerPhase::Testing,
        }));
        assert!(state.active.is_empty());
        assert_eq!(state.interrupted, 1);
        Ok(())
    }

    #[test]
    fn recent_display_is_bounded_without_losing_summary_counts() -> Result<()> {
        let root = tempfile::tempdir()?;
        fs::write(root.path().join("a.go"), "package p\nvar a = true\n")?;
        let mutations =
            mutation::discover(root.path(), vec!["a.go".into()], &Scope::new(&[], &[])?)?;
        let mut state = RunState::default();
        for id in 1..=RECENT_LIMIT + 20 {
            state.apply(&RunEvent::Started {
                id,
                worker: 1,
                mutation: &mutations[0],
            });
            state.apply(&RunEvent::Finished {
                worker: 1,
                result: &MutationResult {
                    id,
                    mutation: mutations[0].clone(),
                    state: ExecutionState::Completed,
                    outcome: Some(Outcome::Killed),
                    output: None,
                    error: None,
                },
            });
        }
        assert_eq!(state.summary.killed, RECENT_LIMIT + 20);
        assert_eq!(state.recent.len(), RECENT_LIMIT);
        assert_eq!(state.recent.front().unwrap().id, 21);
        assert_eq!(state.recent.back().unwrap().id, RECENT_LIMIT + 20);
        assert!(state.active.is_empty());
        Ok(())
    }
}
