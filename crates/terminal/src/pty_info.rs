use gpui::{Context, Task};
use parking_lot::{MappedRwLockReadGuard, Mutex, RwLock, RwLockReadGuard};
use std::{path::PathBuf, sync::Arc};

#[cfg(target_os = "windows")]
use windows::Win32::{Foundation::HANDLE, System::Threading::GetProcessId};

use sysinfo::{Pid, Process, ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};

use crate::{Event, Terminal};

#[derive(Clone, Copy)]
pub struct ProcessIdGetter {
    handle: i32,
    fallback_pid: u32,
}

impl ProcessIdGetter {
    pub(crate) fn new(handle: i32, fallback_pid: u32) -> ProcessIdGetter {
        ProcessIdGetter {
            handle,
            fallback_pid,
        }
    }

    pub fn fallback_pid(&self) -> Pid {
        Pid::from_u32(self.fallback_pid)
    }
}

#[cfg(unix)]
impl ProcessIdGetter {
    fn pid(&self) -> Option<Pid> {
        // Negative pid means error.
        // Zero pid means no foreground process group is set on the PTY yet.
        // Avoid killing the current process by returning a zero pid.
        let pid = unsafe { libc::tcgetpgrp(self.handle) };
        if pid > 0 {
            return Some(Pid::from_u32(pid as u32));
        }

        if self.fallback_pid > 0 {
            return Some(Pid::from_u32(self.fallback_pid));
        }

        None
    }
}

#[cfg(windows)]
impl ProcessIdGetter {
    fn pid(&self) -> Option<Pid> {
        let pid = unsafe { GetProcessId(HANDLE(self.handle as _)) };
        // the GetProcessId may fail and returns zero, which will lead to a stack overflow issue
        if pid == 0 {
            // in the builder process, there is a small chance, almost negligible,
            // that this value could be zero, which means child_watcher returns None,
            // GetProcessId returns 0.
            if self.fallback_pid == 0 {
                return None;
            }
            return Some(Pid::from_u32(self.fallback_pid));
        }
        Some(Pid::from_u32(pid))
    }
}

#[derive(Clone, Debug)]
pub(crate) struct ProcessInfo {
    pub(crate) name: String,
    pub(crate) cwd: PathBuf,
    pub(crate) argv: Vec<String>,
}

/// How many processes above the one in front the shell is looked for.
const MAX_SHELL_DEPTH: usize = 8;

/// The shell among the terminal's processes: its own child, or, when that
/// is macOS's `login`, the child of `login` that the process in the
/// foreground is or comes from (unknown while `login` itself is in front).
/// Until 2026-11-19 only a process in front that was `login`'s child
/// itself told: with a program of the shell in front at every refresh,
/// the shell stayed unknown for as long as the program ran.
fn choose_shell_pid(
    child: Pid,
    child_is_login: bool,
    foreground: Pid,
    mut parent_of: impl FnMut(Pid) -> Option<Pid>,
) -> Option<Pid> {
    if !child_is_login {
        return Some(child);
    }
    if foreground == child {
        return None;
    }
    let mut process = foreground;
    for _ in 0..MAX_SHELL_DEPTH {
        let parent = parent_of(process)?;
        if parent == child {
            return Some(process);
        }
        process = parent;
    }
    None
}

/// A program the shell started is in front: another process than the
/// shell, once the shell is known. On macOS the shell has the terminal
/// before a refresh saw it as `login`'s child; compared with `login`, as
/// until 2026-11-19, the shell itself counted as a program it started.
fn runs_program(shell: Option<Pid>, foreground: Option<Pid>) -> bool {
    shell.is_some_and(|shell| foreground.is_some_and(|foreground| foreground != shell))
}

/// Fetches Zed-relevant Pseudo-Terminal (PTY) process information
pub(crate) struct PtyProcessInfo {
    system: RwLock<System>,
    refresh_kind: ProcessRefreshKind,
    pid_getter: ProcessIdGetter,
    last_foreground_pid: Mutex<Option<Pid>>,
    /// See [`Self::shell_pid`].
    shell_pid: Mutex<Option<Pid>>,
    pub(crate) current: RwLock<Option<ProcessInfo>>,
    task: Mutex<Option<Task<()>>>,
}

impl PtyProcessInfo {
    pub(crate) fn new(pid_getter: ProcessIdGetter) -> PtyProcessInfo {
        // Task enumeration is on by default and would retain a `Process` entry
        // per thread, each pinning an open `/proc/<pid>/task/<tid>/stat` handle
        // on Linux (#58651).
        let process_refresh_kind = ProcessRefreshKind::nothing()
            .with_cmd(UpdateKind::Always)
            .with_cwd(UpdateKind::Always)
            .with_exe(UpdateKind::Always)
            .without_tasks();
        // `System::new_with_specifics` with a process refresh kind would
        // snapshot every process on the machine into this terminal's `System`,
        // retaining one open procfs handle per process for the lifetime of the
        // terminal (#58651). Refresh only the spawned child so that
        // `kill_child_process` works before the first foreground refresh.
        let mut system = System::new();
        system.refresh_processes_specifics(
            ProcessesToUpdate::Some(&[pid_getter.fallback_pid()]),
            true,
            process_refresh_kind,
        );

        PtyProcessInfo {
            system: RwLock::new(system),
            refresh_kind: process_refresh_kind,
            pid_getter,
            last_foreground_pid: Mutex::new(None),
            shell_pid: Mutex::new(None),
            current: RwLock::new(None),
            task: Mutex::new(None),
        }
    }

    pub(crate) fn pid_getter(&self) -> &ProcessIdGetter {
        &self.pid_getter
    }

    /// The shell's process: the terminal's own child, or on macOS, where
    /// that is `login`, the shell `login` started, once a refresh found it
    /// (`login`'s own process until then, see [`Self::shell_runs_program`]).
    pub(crate) fn shell_pid(&self) -> Pid {
        self.shell_pid
            .lock()
            .unwrap_or_else(|| self.pid_getter.fallback_pid())
    }

    /// See [`runs_program`].
    pub(crate) fn shell_runs_program(&self) -> bool {
        runs_program(*self.shell_pid.lock(), self.pid_getter.pid())
    }

    fn refresh(&self) -> Option<MappedRwLockReadGuard<'_, Process>> {
        let pid = self.pid_getter.pid()?;
        let fallback_pid = self.pid_getter.fallback_pid();
        let mut system = self.system.write();
        // sysinfo never evicts processes that are absent from the refreshed pid
        // set, so entries for former foreground processes (each pinning an open
        // `/proc/<pid>/stat` handle on Linux) would otherwise accumulate for as
        // long as this terminal lives (#58651). Rebuild the `System` whenever
        // the foreground process changes to keep the map bounded.
        if self.last_foreground_pid.lock().replace(pid) != Some(pid) {
            *system = System::new();
        }
        let pids = [pid, fallback_pid];
        let pids = if pid == fallback_pid {
            &pids[..1]
        } else {
            &pids[..]
        };
        system.refresh_processes_specifics(ProcessesToUpdate::Some(pids), true, self.refresh_kind);
        let mut shell_pid = self.shell_pid.lock();
        if shell_pid.is_none() {
            let child_is_login = system
                .process(fallback_pid)
                .is_some_and(|child| child.name() == "login");
            *shell_pid = choose_shell_pid(fallback_pid, child_is_login, pid, |process| {
                if system.process(process).is_none() {
                    system.refresh_processes_specifics(
                        ProcessesToUpdate::Some(&[process]),
                        true,
                        self.refresh_kind,
                    );
                }
                system.process(process)?.parent()
            });
        }
        drop(shell_pid);
        drop(system);
        RwLockReadGuard::try_map(self.system.read(), |system| system.process(pid)).ok()
    }

    fn get_child(&self) -> Option<MappedRwLockReadGuard<'_, Process>> {
        let pid = self.pid_getter.fallback_pid();
        RwLockReadGuard::try_map(self.system.read(), |system| system.process(pid)).ok()
    }

    #[cfg(unix)]
    pub(crate) fn kill_current_process(&self) -> bool {
        let Some(pid) = self.pid_getter.pid() else {
            return false;
        };
        unsafe { libc::killpg(pid.as_u32() as i32, libc::SIGKILL) == 0 }
    }

    #[cfg(not(unix))]
    pub(crate) fn kill_current_process(&self) -> bool {
        self.refresh().is_some_and(|process| process.kill())
    }

    pub(crate) fn kill_child_process(&self) -> bool {
        self.get_child().is_some_and(|process| process.kill())
    }

    #[cfg(unix)]
    pub(crate) fn terminate_child_process(&self) -> bool {
        let pid = self.pid_getter.fallback_pid();
        unsafe { libc::killpg(pid.as_u32() as i32, libc::SIGTERM) == 0 }
    }

    #[cfg(not(unix))]
    pub(crate) fn terminate_child_process(&self) -> bool {
        false
    }

    fn load(&self) -> Option<ProcessInfo> {
        let process = self.refresh()?;
        let cwd = process.cwd().map_or(PathBuf::new(), |p| p.to_owned());

        let info = ProcessInfo {
            name: process.name().to_str()?.to_owned(),
            cwd,
            argv: process
                .cmd()
                .iter()
                .filter_map(|s| s.to_str().map(ToOwned::to_owned))
                .collect(),
        };
        *self.current.write() = Some(info.clone());
        Some(info)
    }

    #[cfg(all(test, unix))]
    pub(crate) fn load_for_test(&self) -> Option<ProcessInfo> {
        self.load()
    }

    /// Updates the cached process info, emitting a [`Event::TitleChanged`] event if the Zed-relevant info has changed
    pub(crate) fn emit_title_changed_if_changed(self: &Arc<Self>, cx: &mut Context<'_, Terminal>) {
        if self.task.lock().is_some() {
            return;
        }
        let this = self.clone();
        let change_task = cx.background_executor().spawn(async move {
            let previous = this.current.read().clone();
            let current = this.load();
            let has_changed = match (previous.as_ref(), current.as_ref()) {
                (None, None) => false,
                (Some(prev), Some(now)) => prev.cwd != now.cwd || prev.name != now.name,
                _ => true,
            };
            if has_changed {
                *this.current.write() = current.clone();
            }
            let changed_cwd = match (previous.as_ref(), current.as_ref()) {
                (Some(prev), Some(now)) if prev.cwd != now.cwd => Some(now.cwd.clone()),
                (None, Some(now)) => Some(now.cwd.clone()),
                _ => None,
            };
            (has_changed, changed_cwd)
        });
        let this = Arc::downgrade(self);
        *self.task.lock() = Some(cx.spawn(async move |term, cx| {
            let (has_changed, new_cwd) = change_task.await;
            if has_changed {
                term.update(cx, |terminal, cx| {
                    if let Some(cwd) = new_cwd {
                        terminal.record_cwd_change(cwd);
                    }
                    cx.emit(Event::TitleChanged);
                })
                .ok();
            }
            if let Some(this) = this.upgrade() {
                this.task.lock().take();
            }
        }));
    }

    pub(crate) fn pid(&self) -> Option<Pid> {
        self.pid_getter.pid()
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn the_shell_is_the_child_or_the_one_login_started() {
        let pid = Pid::from_u32;
        // Zed (1) started the terminal's child (10), which started 11, which
        // started the script 12, which started `claude` (13).
        let parent_of = |process: Pid| match process.as_u32() {
            10 => Some(pid(1)),
            11 => Some(pid(10)),
            12 => Some(pid(11)),
            13 => Some(pid(12)),
            _ => None,
        };
        // Linux: the terminal's child is the shell, also while `claude` runs.
        assert_eq!(
            choose_shell_pid(pid(10), false, pid(10), parent_of),
            Some(pid(10))
        );
        assert_eq!(
            choose_shell_pid(pid(10), false, pid(12), parent_of),
            Some(pid(10))
        );
        // macOS: the child is `login`; its child in the foreground is the shell.
        assert_eq!(
            choose_shell_pid(pid(10), true, pid(11), parent_of),
            Some(pid(11))
        );
        // `login` itself tells nothing yet.
        assert_eq!(choose_shell_pid(pid(10), true, pid(10), parent_of), None);
        // A program the shell started tells the shell too, as when the first
        // refresh comes once the script runs.
        assert_eq!(
            choose_shell_pid(pid(10), true, pid(12), parent_of),
            Some(pid(11))
        );
        assert_eq!(
            choose_shell_pid(pid(10), true, pid(13), parent_of),
            Some(pid(11))
        );
        // A process that is gone, or one that doesn't come from `login`.
        assert_eq!(choose_shell_pid(pid(10), true, pid(99), parent_of), None);
        assert_eq!(choose_shell_pid(pid(20), true, pid(13), parent_of), None);
    }

    /// The order on macOS, where Zed starts the tab's shell through
    /// `/usr/bin/login`: `login` (10) has the terminal, then the shell it
    /// started (11), which a refresh sees only with the shell's first
    /// output, then the script typed into the shell (12).
    #[test]
    fn the_shell_is_no_program_it_started() {
        let pid = Pid::from_u32;
        let parent_of = |process: Pid| match process.as_u32() {
            11 => Some(pid(10)),
            12 => Some(pid(11)),
            _ => None,
        };
        let mut shell = choose_shell_pid(pid(10), true, pid(10), parent_of);
        assert!(!runs_program(shell, Some(pid(10))));
        // The shell is in front, and no refresh ran since.
        assert!(!runs_program(shell, Some(pid(11))));
        shell = choose_shell_pid(pid(10), true, pid(11), parent_of);
        assert!(!runs_program(shell, Some(pid(11))));
        assert!(runs_program(shell, Some(pid(12))));
        // A terminal without a process in front.
        assert!(!runs_program(shell, None));
    }

    /// Regression test for <https://github.com/zed-industries/zed/issues/58651>:
    /// on Linux, sysinfo keeps an open `/proc/<pid>/stat` handle for every
    /// `Process` entry retained in a `System`, and never evicts entries that are
    /// absent from the refreshed pid set. The per-terminal `System` must
    /// therefore not snapshot every process on the machine, nor accumulate an
    /// entry per foreground process that has ever run in this terminal.
    #[test]
    #[allow(
        clippy::disallowed_methods,
        reason = "the test needs real short-lived child processes and may block"
    )]
    fn process_map_stays_bounded() {
        let mut info = PtyProcessInfo::new(ProcessIdGetter::new(-1, std::process::id()));
        assert!(
            info.get_child().is_some(),
            "the spawned child must be inspectable for kill_child_process \
             before the first foreground refresh"
        );
        assert!(info.load_for_test().is_some());
        let initial_len = info.system.read().processes().len();
        assert!(
            initial_len <= 2,
            "creating a terminal retained {initial_len} process entries"
        );

        for _ in 0..3 {
            let mut child = std::process::Command::new("sleep")
                .arg("30")
                .spawn()
                .expect("failed to spawn child process");
            info.pid_getter = ProcessIdGetter::new(-1, child.id());
            assert!(info.load_for_test().is_some());
            child.kill().expect("failed to kill child process");
            child.wait().expect("failed to wait for child process");
        }

        let churned_len = info.system.read().processes().len();
        assert!(
            churned_len <= 2,
            "foreground process churn retained {churned_len} process entries"
        );
    }
}
