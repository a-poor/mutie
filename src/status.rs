use std::{
    io::{self, IsTerminal, Write},
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use crossterm::{
    cursor::{MoveTo, Show},
    execute,
    style::ResetColor,
    terminal::{
        Clear, ClearType, DisableLineWrap, EnableLineWrap, EnterAlternateScreen,
        LeaveAlternateScreen,
    },
};
use ratatui::{
    Frame, Terminal,
    backend::CrosstermBackend,
    layout::{Constraint, Layout},
    style::{Color, Style, Stylize},
    text::{Line, Span},
    widgets::Paragraph,
};
use tokio::{sync::watch, task::JoinHandle};

use crate::{
    cancellation::Cancellation,
    cli::UiMode,
    config::RunConfig,
    coordinator::{Coordinator, RunState},
    report::Outcome,
};

pub fn select(config: &RunConfig) -> Result<bool> {
    select_mode(
        config.ui,
        config.list || config.check || config.json,
        io::stdin().is_terminal(),
        io::stdout().is_terminal(),
        std::env::var_os("CI").is_some(),
        std::env::var("TERM").is_ok_and(|term| term == "dumb"),
    )
}

fn select_mode(
    mode: UiMode,
    list: bool,
    stdin_tty: bool,
    stdout_tty: bool,
    ci: bool,
    dumb: bool,
) -> Result<bool> {
    if list || mode == UiMode::Plain {
        return Ok(false);
    }
    let supported = stdin_tty && stdout_tty && !dumb;
    Ok(supported && !ci)
}

// Also prevents another draw after a worker panic has restored the terminal.
static LIVE: AtomicBool = AtomicBool::new(false);

pub struct LiveTerminal {
    terminal: Terminal<CrosstermBackend<io::Stdout>>,
    restored: bool,
}

impl LiveTerminal {
    pub fn start(cancellation: Cancellation) -> Result<Self> {
        let previous_hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            cancellation.cancel();
            if LIVE.swap(false, Ordering::SeqCst) {
                let _ = restore_writer(&mut io::stdout());
            }
            previous_hook(info);
        }));
        Self::initialize().context("initializing live terminal status")
    }

    fn initialize() -> Result<Self> {
        // This display does not read keys. Keep normal terminal input and
        // signals, so Ctrl-C uses the existing cancellation/draining path.
        let terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;
        let size = terminal.size()?;
        ensure!(
            size.width > 0 && size.height > 0,
            "terminal has no drawable area"
        );
        let mut session = Self {
            terminal,
            restored: false,
        };
        // Arm cleanup before the first write, including partial setup failures.
        LIVE.store(true, Ordering::SeqCst);
        execute!(
            session.terminal.backend_mut(),
            EnterAlternateScreen,
            DisableLineWrap
        )?;
        session.terminal.hide_cursor()?;
        // Fresh buffers are already empty. Terminal::clear in the pinned
        // Ratatui queries the cursor; the alternate screen needs no saved anchor.
        execute!(
            session.terminal.backend_mut(),
            Clear(ClearType::All),
            MoveTo(0, 0)
        )?;
        Ok(session)
    }

    fn draw(&mut self, state: &RunState, cancelling: bool) -> Result<()> {
        ensure!(
            LIVE.load(Ordering::SeqCst),
            "terminal session stopped after a panic"
        );
        self.terminal
            .draw(|frame| render(frame, state, Instant::now(), cancelling))
            .context("drawing live terminal status")?;
        Ok(())
    }

    fn restore(&mut self) -> Result<()> {
        if self.restored {
            return Ok(());
        }
        self.restored = true;
        if LIVE.swap(false, Ordering::SeqCst) {
            restore_writer(self.terminal.backend_mut()).context("restoring terminal")?;
        }
        Ok(())
    }
}

impl Drop for LiveTerminal {
    fn drop(&mut self) {
        let _ = self.restore();
    }
}

fn restore_writer(writer: &mut impl Write) -> io::Result<()> {
    let reset = execute!(writer, ResetColor);
    let wrap = execute!(writer, EnableLineWrap);
    let leave = execute!(writer, LeaveAlternateScreen);
    let show = execute!(writer, Show);
    let flush = writer.flush();
    reset.and(wrap).and(leave).and(show).and(flush)
}

/// Refresh at most ten times per second, coalescing state snapshots. A display
/// failure requests cancellation but never drops the engine or its active workers.
pub async fn drive(
    mut engine: JoinHandle<(Coordinator, Result<()>)>,
    updates: watch::Receiver<RunState>,
    terminal: &mut Option<LiveTerminal>,
    cancellation: &Cancellation,
) -> Result<(Coordinator, Result<()>)> {
    let mut interval = tokio::time::interval(Duration::from_millis(100));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut display_error = None;
    let finished = loop {
        tokio::select! {
            result = &mut engine => break result,
            _ = interval.tick(), if terminal.is_some() => {
                let state = updates.borrow().clone();
                if let Err(error) = terminal.as_mut().unwrap().draw(&state, cancellation.is_cancelled()) {
                    cancellation.cancel();
                    display_error = Some(error);
                    if let Some(mut terminal) = terminal.take()
                        && let Err(error) = terminal.restore() {
                        display_error = Some(display_error.unwrap().context(format!("{error:#}")));
                    }
                }
            }
        }
    };
    if let Some(mut terminal) = terminal.take()
        && let Err(error) = terminal.restore()
    {
        display_error = Some(error);
    }
    let (coordinator, result) = finished.context("run coordinator panicked")?;
    let result = match (result, display_error) {
        (result, None) => result,
        (Ok(()), Some(error)) => Err(error),
        (Err(run), Some(display)) => Err(display.context(format!("run stopped: {run:#}"))),
    };
    Ok((coordinator, result))
}

pub fn print_summary(coordinator: &Coordinator) {
    let Some(path) = coordinator.report_path() else {
        return;
    };
    let state = &coordinator.state;
    println!("\n{}", state.summary);
    println!(
        "Run {} in {:.2}s",
        state.status,
        state.started.elapsed().as_secs_f64()
    );
    println!("{}", state.workspace_metrics.summary());
    if state.pending() > 0 || state.interrupted > 0 {
        println!(
            "Unfinished: {} pending, {} interrupted",
            state.pending(),
            state.interrupted
        );
    }
    if coordinator.report_finished && state.summary.not_checked > 0 {
        println!(
            "Check the rest later: mutie rerun {} --unchecked",
            path.display()
        );
    }
    if coordinator.report_finished {
        println!("Report saved: {}", path.join("summary.txt").display());
    } else {
        println!("Report incomplete: {}", path.display());
    }
}

fn safe_text(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

fn outcome_style(outcome: Option<Outcome>) -> Style {
    Style::default().fg(match outcome {
        Some(Outcome::Killed) => Color::Green,
        Some(Outcome::Missed | Outcome::Error) => Color::Red,
        Some(Outcome::Timeout | Outcome::BuildFailed) | None => Color::Yellow,
    })
}

fn outcome_counts(state: &RunState, labels: [&str; 5], separator: &str) -> Line<'static> {
    let mut spans = vec![Span::raw(" ")];
    for (index, ((count, outcome), label)) in [
        (state.summary.killed, Outcome::Killed),
        (state.summary.missed, Outcome::Missed),
        (state.summary.timeout, Outcome::Timeout),
        (state.summary.build_failed, Outcome::BuildFailed),
        (state.summary.errors, Outcome::Error),
    ]
    .into_iter()
    .zip(labels)
    .enumerate()
    {
        if index > 0 {
            spans.push(Span::raw(separator.to_owned()));
        }
        spans.push(Span::styled(
            format!("{count} {label}"),
            outcome_style(Some(outcome)),
        ));
    }
    Line::from(spans)
}

fn render(frame: &mut Frame, state: &RunState, now: Instant, cancelling: bool) {
    let area = frame.area();
    if area.is_empty() {
        return;
    }
    let elapsed = now.saturating_duration_since(state.started);
    let spinner = ["|", "/", "-", "\\"][(elapsed.as_millis() / 100 % 4) as usize];
    let phase = if cancelling {
        "stopping"
    } else {
        state.phase.name()
    };
    let header = Line::from(vec![
        Span::styled(format!(" {spinner} mutie "), Style::new().cyan().bold()),
        Span::raw(format!("{phase}  {:.1}s", elapsed.as_secs_f64())),
    ]);
    let total = state
        .total
        .map(|n| n.to_string())
        .unwrap_or_else(|| "?".into());
    let progress = Line::from(format!(
        " Mutations {}/{total}  |  Workers {}/{}",
        state.summary.total(),
        state.active.len(),
        state.workers
    ));
    let mut counts = outcome_counts(
        state,
        ["killed", "missed", "timeout", "build failed", "errors"],
        " | ",
    );
    if counts.width() > area.width as usize {
        counts = outcome_counts(state, ["kill", "miss", "time", "build", "err"], " ");
    }
    if counts.width() > area.width as usize {
        counts = outcome_counts(state, ["K", "M", "T", "B", "E"], " ");
    }
    let mut hint = Line::from(if cancelling {
        " Stopping workers and saving results..."
    } else {
        " Ctrl-C to stop  |  Test output saved in report logs"
    })
    .dim();
    if hint.width() > area.width as usize {
        hint = Line::from(if cancelling {
            " Stopping; saving results..."
        } else {
            " Ctrl-C to stop | Logs saved"
        })
        .dim();
    }
    if area.height <= 4 {
        frame.render_widget(Paragraph::new(vec![header, progress, counts, hint]), area);
        return;
    }
    let [heading, body, footer] = Layout::vertical([
        Constraint::Length(3),
        Constraint::Min(0),
        Constraint::Length(1),
    ])
    .areas(area);
    frame.render_widget(Paragraph::new(vec![header, progress, counts]), heading);
    frame.render_widget(hint, footer);
    let available = usize::from(body.height);
    // Reserve a result heading and at least one result on ordinary screens.
    // Worker positions never depend on activity or on the number of results.
    let worker_space = available.saturating_sub(2);
    let worker_slots = if state.workers > worker_space {
        worker_space.saturating_sub(1)
    } else {
        state.workers
    };
    let hidden_workers = state.workers.saturating_sub(worker_slots);
    let worker_rows = worker_slots + usize::from(hidden_workers > 0 && worker_space > 0);
    let recent_slots = available.saturating_sub(worker_rows + 1);
    let mut lines = Vec::new();
    for worker in 1..=worker_slots {
        let prefix = if area.width < 70 {
            format!("w{worker}")
        } else {
            format!("worker {worker}")
        };
        let Some(active) = state.active.get(&worker) else {
            lines.push(Line::from(format!("   {prefix} idle")).dim());
            continue;
        };
        let elapsed = now.saturating_duration_since(active.started).as_secs_f64();
        let details = if area.width < 70 {
            let phase = match active.phase {
                crate::coordinator::WorkerPhase::Preparing => "prep",
                crate::coordinator::WorkerPhase::Running => "run",
                crate::coordinator::WorkerPhase::Building => "build",
                crate::coordinator::WorkerPhase::Testing => "test",
            };
            format!(
                "{phase} #{} {elapsed:.1}s {}",
                active.id,
                safe_text(&active.description)
            )
        } else {
            format!(
                "{:9} #{:06} ({elapsed:.1}s) {}",
                active.phase.name(),
                active.id,
                safe_text(&active.description)
            )
        };
        lines.push(Line::from(vec![
            Span::styled(format!(" {spinner} {prefix} "), Style::new().cyan()),
            Span::raw(details),
        ]));
    }
    if hidden_workers > 0 && worker_space > 0 {
        let active = state
            .active
            .keys()
            .filter(|worker| **worker > worker_slots)
            .count();
        lines.push(Line::from(format!("   + {hidden_workers} workers ({active} active)")).dim());
    }
    lines.push(Line::from(" Results · newest at bottom").bold());
    for result in state
        .recent
        .iter()
        .rev()
        .take(recent_slots)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
    {
        let outcome = result
            .outcome
            .map(|o| o.to_string())
            .unwrap_or_else(|| "interrupted".into());
        let duration = result
            .elapsed
            .map(|d| format!(" ({:.1}s)", d.as_secs_f64()))
            .unwrap_or_default();
        lines.push(Line::from(vec![
            Span::styled(format!("   {outcome:12} "), outcome_style(result.outcome)),
            Span::raw(format!(
                "#{:06}{duration} {}",
                result.id,
                safe_text(&result.description)
            )),
        ]));
    }
    if state.recent.is_empty() && recent_slots > 0 {
        lines.push(
            Line::from(match state.phase {
                crate::coordinator::Phase::Snapshot => "   Preparing isolated workspaces...",
                crate::coordinator::Phase::Baseline => "   Running baseline tests...",
                crate::coordinator::Phase::Discovery => "   Discovering eligible mutations...",
                crate::coordinator::Phase::Inventory => "   Saving mutation inventory and diffs...",
                crate::coordinator::Phase::Mutations => "   Waiting for completed mutations...",
            })
            .dim(),
        );
    }
    frame.render_widget(Paragraph::new(lines), body);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::coordinator::{ActiveWorker, Phase, RecentResult, WorkerPhase};
    use ratatui::{TerminalOptions, Viewport, backend::TestBackend, buffer::Buffer, layout::Rect};

    fn text(buffer: &Buffer) -> String {
        buffer
            .content
            .chunks(buffer.area.width as usize)
            .map(|row| {
                row.iter()
                    .map(|cell| cell.symbol())
                    .collect::<String>()
                    .trim_end()
                    .to_owned()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn state() -> RunState {
        let mut state = RunState {
            phase: Phase::Mutations,
            total: Some(8),
            workers: 2,
            ..RunState::default()
        };
        state.summary.killed = 2;
        state.summary.missed = 1;
        state.active.insert(
            1,
            ActiveWorker {
                id: 4,
                description: "calc.go:8:3: + -> -".into(),
                started: state.started,
                phase: WorkerPhase::Building,
            },
        );
        state.active.insert(
            2,
            ActiveWorker {
                id: 5,
                description: "ready.go:4:2: true -> false".into(),
                started: state.started,
                phase: WorkerPhase::Testing,
            },
        );
        state.recent.push_back(RecentResult {
            id: 1,
            description: "add.go:3:2: + -> -".into(),
            outcome: Some(Outcome::Killed),
            elapsed: Some(Duration::from_millis(200)),
        });
        state
    }

    #[test]
    fn mode_selection_accounts_for_ttys_ci_dumb_terminals_and_listing() -> Result<()> {
        for (input, output, ci, dumb, expected) in [
            (true, true, false, false, true),
            (true, true, true, false, false),
            (false, true, false, false, false),
            (true, false, false, false, false),
            (true, true, false, true, false),
        ] {
            assert_eq!(
                select_mode(UiMode::Auto, false, input, output, ci, dumb)?,
                expected
            );
        }
        assert!(!select_mode(
            UiMode::Plain,
            false,
            true,
            true,
            false,
            false
        )?);
        assert!(!select_mode(UiMode::Auto, true, false, false, false, true)?);
        Ok(())
    }

    #[test]
    fn complete_frame_shows_workers_results_and_summary_with_semantic_styles() -> Result<()> {
        let state = state();
        let mut terminal = Terminal::new(TestBackend::new(88, 10))?;
        terminal
            .draw(|frame| render(frame, &state, state.started + Duration::from_secs(2), false))?;
        let buffer = terminal.backend().buffer();
        assert_eq!(
            text(buffer),
            concat!(
                " | mutie mutations  2.0s\n",
                " Mutations 3/8  |  Workers 2/2\n",
                " 2 killed | 1 missed | 0 timeout | 0 build failed | 0 errors\n",
                " | worker 1 building  #000004 (2.0s) calc.go:8:3: + -> -\n",
                " | worker 2 testing   #000005 (2.0s) ready.go:4:2: true -> false\n",
                " Results · newest at bottom\n",
                "   killed       #000001 (0.2s) add.go:3:2: + -> -\n",
                "\n\n",
                " Ctrl-C to stop  |  Test output saved in report logs"
            )
        );
        assert_eq!(buffer[(3, 6)].fg, Color::Green);
        assert_eq!(buffer[(12, 2)].fg, Color::Red);
        Ok(())
    }

    #[test]
    fn elapsed_and_activity_change_without_completion_and_shorter_frames_clear_old_rows()
    -> Result<()> {
        let mut state = state();
        let mut terminal = Terminal::new(TestBackend::new(88, 10))?;
        terminal.draw(|frame| render(frame, &state, state.started, false))?;
        let before = terminal.backend().buffer().clone();
        terminal.draw(|frame| {
            render(
                frame,
                &state,
                state.started + Duration::from_millis(300),
                false,
            )
        })?;
        assert_ne!(&before, terminal.backend().buffer());
        assert!(text(terminal.backend().buffer()).contains("(0.3s)"));
        state.active.clear();
        state.recent.clear();
        terminal.draw(|frame| render(frame, &state, state.started, true))?;
        let after = text(terminal.backend().buffer());
        assert!(after.contains("stopping"));
        assert!(!after.contains("calc.go"));
        assert!(!after.contains("ready.go"));
        assert!(!after.contains("add.go"));
        Ok(())
    }

    #[test]
    fn tiny_resized_and_offset_frames_clip_unicode_and_hide_excess_workers() -> Result<()> {
        let mut state = state();
        state.workers = 12;
        for worker in 3..=12 {
            state.active.insert(
                worker,
                ActiveWorker {
                    id: worker,
                    description: "路径/long-name-e\u{301}😀.go\x1b[2J\n:1:1".repeat(3),
                    started: state.started,
                    phase: WorkerPhase::Preparing,
                },
            );
        }
        let mut terminal = Terminal::new(TestBackend::new(90, 14))?;
        terminal.draw(|frame| render(frame, &state, state.started, false))?;
        assert!(text(terminal.backend().buffer()).contains("workers (5 active)"));
        assert!(!text(terminal.backend().buffer()).contains('\x1b'));
        for (width, height) in [(30, 6), (1, 1), (0, 0), (80, 24), (50, 3)] {
            terminal.backend_mut().resize(width, height);
            terminal.draw(|frame| render(frame, &state, state.started, false))?;
            assert_eq!(
                terminal.backend().buffer().area,
                Rect::new(0, 0, width, height)
            );
        }
        let mut offset = Terminal::with_options(
            TestBackend::new(100, 24),
            TerminalOptions {
                viewport: Viewport::Fixed(Rect::new(5, 3, 88, 10)),
            },
        )?;
        offset.draw(|frame| render(frame, &state, state.started, false))?;
        assert_eq!(offset.backend().buffer()[(6, 3)].symbol(), "|");
        assert_eq!(offset.backend().buffer()[(0, 0)].symbol(), " ");
        Ok(())
    }

    #[test]
    fn narrow_summary_keeps_every_outcome_visible_and_workers_expand_with_height() -> Result<()> {
        let mut state = state();
        state.total = Some(77);
        state.workers = 6;
        state.summary.killed = 53;
        state.summary.missed = 18;
        state.summary.timeout = 3;
        state.summary.build_failed = 2;
        state.summary.errors = 1;
        for worker in 3..=6 {
            state.active.insert(
                worker,
                ActiveWorker {
                    id: worker,
                    description: "parser.go:245:7: == -> !=".into(),
                    started: state.started,
                    phase: WorkerPhase::Running,
                },
            );
        }
        let mut terminal = Terminal::new(TestBackend::new(48, 9))?;
        terminal.draw(|frame| render(frame, &state, state.started, false))?;
        let narrow = text(terminal.backend().buffer());
        assert!(
            narrow.contains("53 kill 18 miss 3 time 2 build 1 err"),
            "{narrow}"
        );
        assert!(narrow.contains("Ctrl-C to stop | Logs saved"));
        assert!(narrow.contains("w1 build #4 0.0s calc.go:8:3"));
        assert!(narrow.contains("+ 4 workers (4 active)"));
        assert!(narrow.contains("killed"));
        terminal.backend_mut().resize(100, 10);
        terminal.draw(|frame| render(frame, &state, state.started, false))?;
        let wide = text(terminal.backend().buffer());
        assert!(wide.contains("worker 3 running   #000003"), "{wide}");
        assert!(wide.contains("+ 3 workers (3 active)"));
        assert!(!wide.contains("worker 4"));
        terminal.backend_mut().resize(100, 12);
        terminal.draw(|frame| render(frame, &state, state.started, false))?;
        assert!(text(terminal.backend().buffer()).contains("worker 6 running"));
        Ok(())
    }

    #[test]
    fn worker_rows_stay_fixed_through_idle_reuse_and_new_results() -> Result<()> {
        let mut state = state();
        let mut terminal = Terminal::new(TestBackend::new(100, 10))?;
        terminal.draw(|frame| render(frame, &state, state.started, false))?;
        let row = |buffer: &Buffer, y: u16| -> String {
            (0..buffer.area.width)
                .map(|x| buffer[(x, y)].symbol())
                .collect::<String>()
                .trim_end()
                .to_owned()
        };
        let second = row(terminal.backend().buffer(), 4);
        let first = state.active.remove(&1).unwrap();
        for (name, outcome) in [
            ("second.go", Outcome::Missed),
            ("third.go", Outcome::BuildFailed),
            ("fourth.go", Outcome::Timeout),
            ("last.go", Outcome::Error),
        ] {
            state.recent.push_back(RecentResult {
                id: 1,
                description: name.into(),
                outcome: Some(outcome),
                elapsed: None,
            });
        }
        terminal.draw(|frame| render(frame, &state, state.started, false))?;
        let buffer = terminal.backend().buffer();
        assert_eq!(row(buffer, 3), "   worker 1 idle");
        assert_eq!(row(buffer, 4), second);
        assert_eq!(row(buffer, 6), "   build failed #000001 third.go");
        assert_eq!(row(buffer, 7), "   timeout      #000001 fourth.go");
        assert_eq!(row(buffer, 8), "   error        #000001 last.go");
        assert_eq!(
            buffer[(3, 6)].fg,
            outcome_style(Some(Outcome::BuildFailed)).fg.unwrap()
        );
        state.active.insert(
            1,
            ActiveWorker {
                id: 6,
                phase: WorkerPhase::Preparing,
                ..first
            },
        );
        state.recent.clear();
        terminal.draw(|frame| render(frame, &state, state.started, false))?;
        let buffer = terminal.backend().buffer();
        assert!(row(buffer, 3).contains("worker 1 preparing #000006"));
        assert_eq!(row(buffer, 4), second);
        assert_eq!(row(buffer, 6), "   Waiting for completed mutations...");
        Ok(())
    }

    #[test]
    fn results_use_remaining_height_and_follow_completions_after_resize() -> Result<()> {
        let mut state = state();
        state.recent.clear();
        for id in 1..=20 {
            state.recent.push_back(RecentResult {
                id,
                description: format!("目录/file{id}.go:1:1: true -> false"),
                outcome: Some(Outcome::Missed),
                elapsed: Some(Duration::from_secs(2)),
            });
        }
        let mut terminal = Terminal::new(TestBackend::new(100, 24))?;
        terminal.draw(|frame| render(frame, &state, state.started, false))?;
        let tall = text(terminal.backend().buffer());
        assert_eq!(tall.matches("(2.0s)").count(), 17);
        assert!(!tall.contains("#000003"));
        assert!(tall.contains("file4.go"));
        assert!(tall.contains("#000020 (2.0s)"));
        assert!(tall.contains("file20.go"));
        terminal.backend_mut().resize(100, 12);
        terminal.draw(|frame| render(frame, &state, state.started, false))?;
        let short = text(terminal.backend().buffer());
        assert_eq!(short.matches("(2.0s)").count(), 5);
        assert!(!short.contains("file15.go"));
        assert!(short.contains("file16.go"));
        assert!(short.contains("file20.go"));
        state.recent.push_back(RecentResult {
            id: 21,
            description: "stopped.go:3:1".into(),
            outcome: None,
            elapsed: None,
        });
        terminal.draw(|frame| render(frame, &state, state.started, true))?;
        let updated = text(terminal.backend().buffer());
        assert!(!updated.contains("file16.go"));
        assert!(updated.contains("interrupted  #000021 stopped.go"));
        terminal.backend_mut().resize(100, 30);
        terminal.draw(|frame| render(frame, &state, state.started, true))?;
        let grown = text(terminal.backend().buffer());
        assert!(grown.contains("file1.go"));
        assert!(grown.contains("stopped.go"));
        Ok(())
    }

    #[test]
    fn restoration_attempts_alternate_screen_wrapping_and_cursor_even_if_reset_fails() {
        #[derive(Default)]
        struct Writer {
            first: bool,
            bytes: Vec<u8>,
            flushed: bool,
        }
        impl Write for Writer {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                if !self.first {
                    self.first = true;
                    return Err(io::Error::other("failed write"));
                }
                self.bytes.extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                self.flushed = true;
                Ok(())
            }
        }
        let mut writer = Writer::default();
        assert!(restore_writer(&mut writer).is_err());
        assert!(String::from_utf8_lossy(&writer.bytes).contains("\x1b[?7h"));
        assert!(String::from_utf8_lossy(&writer.bytes).contains("\x1b[?1049l"));
        assert!(String::from_utf8_lossy(&writer.bytes).contains("\x1b[?25h"));
        assert!(writer.flushed);
    }
}
