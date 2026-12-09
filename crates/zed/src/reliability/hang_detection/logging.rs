use std::fmt::Display;
use std::panic::Location;
use std::thread::ThreadId;
use std::time::{Duration, Instant};

use collections::{HashMap, HashSet};
use gpui::profiler::hang::{HangTrigger, SerializedHangContributor, SerializedHangIncident};
use itertools::Itertools;
use log::info;

/// How long after a place's hang is logged its next hangs are counted
/// instead of logged, so that a place that hangs every second doesn't fill
/// the log.
const HOLD_FOR: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Copy, Hash, Eq, PartialEq)]
enum PerfIssue {
    Foreground(&'static Location<'static>),
    Background(&'static Location<'static>),
    Action(&'static str),
    /// The dispatch of an input event of this kind, as `mouse_up`: the
    /// handlers of a click or of a key run in it.
    Input(&'static str),
    Draw,
    Present,
}

impl Display for PerfIssue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PerfIssue::Foreground(location) => write!(f, "foreground task {location}"),
            PerfIssue::Background(location) => write!(f, "background task {location}"),
            PerfIssue::Action(name) => write!(f, "action {name}"),
            PerfIssue::Input(kind) => write!(f, "input {kind}"),
            PerfIssue::Draw => write!(f, "draw of a window"),
            PerfIssue::Present => write!(f, "presentation of a frame"),
        }
    }
}

/// A hang that was logged, and what its place did in the time after.
struct Reported {
    at: Instant,
    /// How long the hang had run when it was logged: one that still ran
    /// then went on.
    ran: Duration,
    /// The place's hangs since, which the log left out.
    more: u32,
    /// The longest of them all.
    longest: Duration,
}

pub struct Reporter {
    history: HashMap<PerfIssue, Reported>,
    /// The hangs the previous check saw, by place and start. One that still
    /// ran then shows up in the next check again, running or ended.
    seen_before: HashSet<(PerfIssue, Instant)>,
    seen_now: HashSet<(PerfIssue, Instant)>,
    report_longer_then: Duration,
    foreground_thread: ThreadId,
}

type ReportMade = bool;
impl Reporter {
    pub fn new(report_longer_then: Duration, foreground_thread: ThreadId) -> Self {
        Self {
            history: HashMap::default(),
            seen_before: HashSet::default(),
            seen_now: HashSet::default(),
            report_longer_then,
            foreground_thread,
        }
    }
    pub fn check_and_report(
        &mut self,
        now: Instant,
        task_stats: &[gpui::ThreadTaskStatistics],
        action_stats: &gpui::ActionStatistics,
        incidents: &[SerializedHangIncident],
    ) -> ReportMade {
        for line in self.end_holds(now) {
            info!("{line}");
        }
        for line in self.report_hanging_inputs_and_draws(now, incidents) {
            info!("{line}");
        }

        let mut reported_task_hangs = false;
        reported_task_hangs |= self.report_hanging_foreground(now, &task_stats);
        reported_task_hangs |= self.report_hanging_background(now, &task_stats);

        self.report_hanging_actions(now, action_stats);
        self.seen_before = std::mem::take(&mut self.seen_now);
        reported_task_hangs
    }

    /// Whether to log this hang. A place's first hang is logged, and those
    /// of the `HOLD_FOR` after it are counted.
    ///
    /// Until 2026-11-18 a place was logged once in a run of Zed: the hold
    /// began a second after the report, where it was meant to end, and never
    /// ended. In the logs of two Macs no place had two entries more than a
    /// second apart in runs of up to 25 hours, so the entries couldn't tell
    /// how often a place hangs.
    fn should_report(
        &mut self,
        issue: PerfIssue,
        start: Instant,
        ran: Duration,
        now: Instant,
    ) -> bool {
        let seen_before = self.seen_before.contains(&(issue, start));
        self.seen_now.insert((issue, start));
        match self.history.get_mut(&issue) {
            Some(reported) => {
                if !seen_before {
                    reported.more += 1;
                }
                reported.longest = reported.longest.max(ran);
                false
            }
            None => {
                self.history.insert(
                    issue,
                    Reported {
                        at: now,
                        ran,
                        more: 0,
                        longest: ran,
                    },
                );
                // One that still runs past its hold was logged when it began.
                !seen_before
            }
        }
    }

    /// Forgets the hangs logged `HOLD_FOR` ago, and tells in a line each
    /// what their places did since that the log left out.
    fn end_holds(&mut self, now: Instant) -> Vec<String> {
        let mut lines = Vec::new();
        self.history.retain(|issue, reported| {
            if now.saturating_duration_since(reported.at) < HOLD_FOR {
                return true;
            }
            if reported.more > 0 {
                lines.push(format!(
                    "Hang repeated: {issue}, {} more in the {HOLD_FOR:?} after its \
                    report, the longest for {:?}",
                    reported.more, reported.longest
                ));
            } else if reported.longest > reported.ran {
                lines.push(format!(
                    "Hang went on: {issue} hung for {:?}",
                    reported.longest
                ));
            }
            false
        });
        lines.sort();
        lines
    }
}

impl Reporter {
    /// The input dispatches, draws and presentations that held the main
    /// thread. They are neither tasks nor actions, so the statistics the
    /// other reports read never have them: a click on a row of the Claude
    /// sidebar runs its handler inside the dispatch of `mouse_up`, and a
    /// frame is drawn from the display's callback. gpui's journal of the
    /// main thread has each of them, in `incidents`, which went to
    /// telemetry only. One that ran inside another piece of work, as a draw
    /// an input dispatch made, is told by the outer one. Logged and counted
    /// by place like the other hangs.
    fn report_hanging_inputs_and_draws(
        &mut self,
        now: Instant,
        incidents: &[SerializedHangIncident],
    ) -> Vec<String> {
        let mut lines = Vec::new();
        // An interval that only went over the frame's budget has no hang.
        let hangs = incidents
            .iter()
            .filter(|incident| incident.trigger == HangTrigger::Threshold)
            .flat_map(|incident| &incident.contributors);
        for hang in hangs {
            let (issue, duration_ms, depth) = match hang {
                SerializedHangContributor::Input {
                    input_kind,
                    duration_ms,
                    depth,
                    ..
                } => (PerfIssue::Input(input_kind), duration_ms, depth),
                SerializedHangContributor::Draw {
                    duration_ms, depth, ..
                } => (PerfIssue::Draw, duration_ms, depth),
                SerializedHangContributor::Present {
                    duration_ms, depth, ..
                } => (PerfIssue::Present, duration_ms, depth),
                SerializedHangContributor::TaskPoll { .. }
                | SerializedHangContributor::Action { .. } => continue,
            };
            if *depth > 0 {
                continue;
            }
            let ran = Duration::from_micros((duration_ms * 1000.0) as u64);
            match self.history.get_mut(&issue) {
                Some(reported) => {
                    reported.more += 1;
                    reported.longest = reported.longest.max(ran);
                }
                None => {
                    self.history.insert(
                        issue,
                        Reported {
                            at: now,
                            ran,
                            more: 0,
                            longest: ran,
                        },
                    );
                    lines.push(format!("Main thread hang detected: {issue} took {ran:?}"));
                }
            }
        }
        lines
    }

    fn report_hanging_foreground(
        &mut self,
        now: Instant,
        task_stats: &[gpui::ThreadTaskStatistics],
    ) -> ReportMade {
        let foreground = self.foreground_thread;
        let Some(foreground) = task_stats.iter().find(|t| t.thread_id == foreground) else {
            return false; // during startup the foreground may not yet have statistics
        };

        let report_longer_then = self.report_longer_then;
        let hangs: Vec<_> = foreground
            .stats
            .longest_poll_times
            .into_iter()
            .filter(|task| task.poll_duration() > report_longer_then)
            .filter(|task| {
                let issue = PerfIssue::Foreground(task.location);
                self.should_report(issue, task.start, task.poll_duration(), now)
            })
            .collect();
        if !hangs.is_empty() {
            info!("New foreground hang detected:\n{}", DisplayTasks(&hangs));
        }

        !hangs.is_empty()
    }

    fn report_hanging_background(
        &mut self,
        now: Instant,
        task_stats: &[gpui::ThreadTaskStatistics],
    ) -> ReportMade {
        let foreground = self.foreground_thread;
        let background = task_stats.iter().filter(move |t| t.thread_id != foreground);

        let report_longer_then = self.report_longer_then;
        let mut report_made = false;
        for worker in background {
            let hangs: Vec<_> = worker
                .stats
                .longest_poll_times
                .into_iter()
                .filter(|stat| stat.poll_duration() > report_longer_then)
                .filter(|task| {
                    let issue = PerfIssue::Background(task.location);
                    self.should_report(issue, task.start, task.poll_duration(), now)
                })
                .collect();

            if hangs.is_empty() {
                continue;
            }

            info!(
                "Background hang detected on {}:\n{}",
                worker.thread_name.as_deref().unwrap_or_else(|| "Unknown"),
                DisplayTasks(&hangs)
            );
            report_made = true;
        }
        report_made
    }

    fn report_hanging_actions(&mut self, now: Instant, action_stats: &gpui::ActionStatistics) {
        let report_longer_then = self.report_longer_then;
        let hangs: Vec<_> = action_stats
            .longest_runtimes(true)
            .filter(|action| action.runtime() > report_longer_then)
            .filter(|action| {
                let issue = PerfIssue::Action(action.name);
                self.should_report(issue, action.start, action.runtime(), now)
            })
            .collect();

        if !hangs.is_empty() {
            info!("Action hang detected:\n{}", DisplayActions(hangs));
        }
    }
}

struct DisplayActions(Vec<gpui::profiler::ActionTiming>);
struct DisplayTasks<'a>(&'a [gpui::TaskTiming]);

impl Display for DisplayActions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Actions(s) that ran too long\n")?;
        for action in self.0.iter().sorted_by_key(|action| action.runtime()).rev() {
            f.write_fmt(format_args!(
                "{:<20} - {}",
                format!("{:?}", action.runtime()), // impl debug does not support alignment
                action.name
            ))?;
            writeln!(f)?;
        }
        Ok(())
    }
}

impl<'a> Display for DisplayTasks<'a> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Tasks(s) that ran too long\n")?;
        for task in self
            .0
            .iter()
            .sorted_by_key(|task| task.poll_duration())
            .rev()
        {
            f.write_fmt(format_args!(
                "{:<20} - {}",
                format!("{:?}", task.poll_duration()), // impl debug does not support alignment
                task.location
            ))?;
            writeln!(f)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{ActionStatistics, TaskStatistics, TaskTiming, ThreadTaskStatistics, YieldTime};

    const LIMIT: Duration = Duration::from_millis(100);
    const SECOND: Duration = Duration::from_secs(1);

    fn place() -> &'static Location<'static> {
        Location::caller()
    }

    fn hang(start: Instant, ran: Duration) -> TaskTiming {
        let mut timing = TaskTiming::placeholder();
        timing.location = place();
        timing.spawned.0 = start;
        timing.start = start;
        timing.end = YieldTime(start + ran);
        timing
    }

    fn thread(thread_id: ThreadId, hangs: &[TaskTiming]) -> ThreadTaskStatistics {
        let mut stats = TaskStatistics::default();
        for (slot, hang) in stats.longest_poll_times.iter_mut().zip(hangs) {
            *slot = *hang;
        }
        ThreadTaskStatistics {
            thread_name: None,
            thread_id,
            stats,
        }
    }

    fn foreground(hangs: &[TaskTiming]) -> Vec<ThreadTaskStatistics> {
        vec![thread(std::thread::current().id(), hangs)]
    }

    #[test]
    fn a_place_that_hangs_again_is_counted_and_logged_again_after_the_hold() {
        let mut reporter = Reporter::new(LIMIT, std::thread::current().id());
        let actions = ActionStatistics::default();
        let start = Instant::now();
        let ran = Duration::from_millis(150);

        let hangs = foreground(&[hang(start, ran)]);
        assert!(reporter.check_and_report(start + SECOND, &hangs, &actions, &[]));
        let hangs = foreground(&[hang(start + SECOND, ran)]);
        assert!(!reporter.check_and_report(start + 2 * SECOND, &hangs, &actions, &[]));
        let hangs = foreground(&[hang(start + 2 * SECOND, 3 * ran)]);
        assert!(!reporter.check_and_report(start + 3 * SECOND, &hangs, &actions, &[]));
        // One too short to be a hang isn't counted.
        let hangs = foreground(&[hang(start + 3 * SECOND, LIMIT / 2)]);
        assert!(!reporter.check_and_report(start + 4 * SECOND, &hangs, &actions, &[]));
        assert!(reporter.end_holds(start + 60 * SECOND).is_empty());
        assert_eq!(
            reporter.end_holds(start + 61 * SECOND),
            [format!(
                "Hang repeated: foreground task {}, 2 more in the 60s after its \
                report, the longest for 450ms",
                place()
            )]
        );

        let hangs = foreground(&[hang(start + 61 * SECOND, ran)]);
        assert!(reporter.check_and_report(start + 62 * SECOND, &hangs, &actions, &[]));
        assert!(reporter.end_holds(start + 122 * SECOND).is_empty());
    }

    #[test]
    fn a_hang_seen_while_it_still_runs_is_one_hang() {
        let mut reporter = Reporter::new(LIMIT, std::thread::current().id());
        let actions = ActionStatistics::default();
        let start = Instant::now();
        let began = start + Duration::from_millis(850);

        let hangs = foreground(&[hang(began, Duration::from_millis(150))]);
        assert!(reporter.check_and_report(start + SECOND, &hangs, &actions, &[]));
        let hangs = foreground(&[hang(began, Duration::from_millis(1150))]);
        assert!(!reporter.check_and_report(start + 2 * SECOND, &hangs, &actions, &[]));
        assert_eq!(
            reporter.end_holds(start + 61 * SECOND),
            [format!("Hang went on: foreground task {} hung for 1.15s", place())]
        );
        // It still runs after its hold: no new hang.
        let hangs = foreground(&[hang(began, Duration::from_millis(61150))]);
        assert!(!reporter.check_and_report(start + 62 * SECOND, &hangs, &actions, &[]));
        let hangs = foreground(&[hang(began, Duration::from_millis(62000))]);
        assert!(!reporter.check_and_report(start + 63 * SECOND, &hangs, &actions, &[]));
        assert_eq!(
            reporter.end_holds(start + 122 * SECOND),
            [format!("Hang went on: foreground task {} hung for 62s", place())]
        );
    }

    fn incident(
        trigger: HangTrigger,
        contributors: Vec<SerializedHangContributor>,
    ) -> SerializedHangIncident {
        SerializedHangIncident {
            measurement_version: gpui::profiler::hang::MEASUREMENT_VERSION,
            phase: "steady",
            trigger,
            start_ms: 0.0,
            active_ms: 0.0,
            stall_ms: 0.0,
            dirty_to_present_ms: None,
            sealed_by: "present",
            busy_fraction: 1.0,
            event_count: contributors.len(),
            small_poll_count: 0,
            small_poll_total_ms: 0.0,
            dropped_events: 0,
            journal_discontinuous: false,
            contributors,
            contributors_elided: 0,
        }
    }

    fn input(input_kind: &'static str, duration_ms: f64) -> SerializedHangContributor {
        SerializedHangContributor::Input {
            input_kind,
            start_ms: 0.0,
            duration_ms,
            caused_invalidation: true,
            depth: 0,
        }
    }

    fn draw(duration_ms: f64, depth: usize) -> SerializedHangContributor {
        SerializedHangContributor::Draw {
            window_id: 1,
            start_ms: 0.0,
            duration_ms,
            dirty_to_draw_ms: None,
            invalidations: 1,
            depth,
        }
    }

    /// A click's handler is no task and no action, and neither is the draw
    /// of a frame: the statistics of tasks and actions never have them.
    #[test]
    fn a_click_or_a_draw_that_holds_the_main_thread_is_logged_and_counted() {
        let mut reporter = Reporter::new(LIMIT, std::thread::current().id());
        let start = Instant::now();

        // The click drew the window before it returned.
        let click = incident(
            HangTrigger::Threshold,
            vec![input("mouse_up", 180.0), draw(150.0, 1)],
        );
        assert_eq!(
            reporter.report_hanging_inputs_and_draws(start, &[click]),
            ["Main thread hang detected: input mouse_up took 180ms"]
        );
        let frame = incident(HangTrigger::Threshold, vec![draw(120.5, 0)]);
        assert_eq!(
            reporter.report_hanging_inputs_and_draws(start + SECOND, &[frame]),
            ["Main thread hang detected: draw of a window took 120.5ms"]
        );
        let click = incident(HangTrigger::Threshold, vec![input("mouse_up", 300.0)]);
        // Many short pieces of work that fill a frame are no hang, and a
        // task's poll is in the report of the tasks.
        let busy = incident(HangTrigger::Budget, vec![input("mouse_move", 20.0)]);
        let poll = incident(
            HangTrigger::Threshold,
            vec![SerializedHangContributor::TaskPoll {
                location: place().into(),
                start_ms: 0.0,
                duration_ms: 200.0,
                depth: 0,
            }],
        );
        let none: [String; 0] = [];
        assert_eq!(
            reporter.report_hanging_inputs_and_draws(start + 2 * SECOND, &[click, busy, poll]),
            none
        );
        assert_eq!(
            reporter.end_holds(start + 61 * SECOND),
            [
                "Hang repeated: input mouse_up, 1 more in the 60s after its \
                report, the longest for 300ms"
            ]
        );
    }

    #[test]
    fn a_place_that_hangs_on_two_workers_at_once_is_logged_once() {
        let mut reporter = Reporter::new(LIMIT, std::thread::current().id());
        let actions = ActionStatistics::default();
        let start = Instant::now();
        let ran = Duration::from_millis(150);
        let worker = || std::thread::spawn(|| std::thread::current().id()).join().unwrap();

        let hangs = [
            thread(worker(), &[hang(start, ran)]),
            thread(worker(), &[hang(start + ran, ran)]),
        ];
        assert!(reporter.check_and_report(start + SECOND, &hangs, &actions, &[]));
        assert_eq!(
            reporter.end_holds(start + 61 * SECOND),
            [format!(
                "Hang repeated: background task {}, 1 more in the 60s after its \
                report, the longest for 150ms",
                place()
            )]
        );
    }
}
