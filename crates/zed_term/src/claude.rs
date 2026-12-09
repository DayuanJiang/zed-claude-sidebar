//! Plain Claude sessions: Claude Code itself as the program a keeper keeps
//! (kind `claude-plain`), started through the sidebar's launcher script,
//! where a kept `claude attach` showed a background session of Claude Code.
//!
//! A session's id and its keeper's name are two things: `/clear` gives the
//! same Claude another session, so the keeper says in a state file,
//! `claude/<name>`, which session its Claude shows now, and every tab that
//! opens a session looks through these files (`zed-term claude`). The files
//! of keepers that went down with the host stay, and say what to start
//! again (`zed-term claude-recover`, and the next tab of the session).

use crate::attach::{self, Missed};
use crate::files::{self, Files, valid_id};
use crate::keeper::remove_if_there;
use crate::protocol::Size;
use crate::Kind;
use anyhow::{Context as _, Result};
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::Write as _;
use std::os::fd::AsRawFd as _;
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant, SystemTime};

/// A state file of a keeper that went down with the host says what to start
/// again for this long. Each start writes it anew, so a session whose only
/// tab is on a Mac that sleeps stays through every boot of a week.
const RECOVERABLE_FOR: Duration = Duration::from_secs(7 * 24 * 3600);
/// The boot script brings an idle session back when a tab showed it within
/// this time. A Mac that sleeps drops its tabs' connections, so the count of
/// tabs at the time the host went down says nothing of them.
const SEEN_FOR: Duration = Duration::from_secs(7 * 24 * 3600);
/// A session that worked is told to go on when its file was written within
/// this time: work that was cut off longer ago isn't taken up unasked.
const CUT_OFF_FOR: Duration = Duration::from_secs(48 * 3600);
/// A registry file whose Claude started more than this before the program
/// the keeper runs is another Claude's, from before a boot gave the pid to
/// this one.
const OLDER_BY: u64 = 10_000;
/// A stale state file goes once it is this old. The host that goes down
/// kills a keeper moments before the tabs that showed its session, and a
/// tab that looks for the session in those moments finds the file of a
/// keeper that ended in this boot: taken away then, nothing would start the
/// session again after the boot. A keeper writes its file at least every 10
/// minutes, so one this old ended minutes ago.
const STALE_AFTER: Duration = Duration::from_secs(15 * 60);
/// A session that worked when the host went down gets the message that says
/// so while the host is up for less than this.
const CUT_OFF_SAID_FOR: Duration = Duration::from_secs(3600);
/// How long a tab waits for another one that opens the same session.
const LOCK_WAIT: Duration = Duration::from_secs(30);
/// How long a keeper has to say that it started, and then to take its tab.
const KEEPER_WAIT: Duration = Duration::from_secs(5);
/// A registry file that changed less than this ago may change again: Claude
/// writes it at the start and the end of a turn, and when `/clear` gives it
/// another session.
const REGISTRY_SETTLES: Duration = Duration::from_secs(1);
/// How long a tab looks again for a keeper of its session while a
/// registry file hasn't settled, before it starts the session or gives up.
const LOOKS_AGAIN_FOR: Duration = Duration::from_secs(2);

pub const STATUS_STARTING: &str = "starting";
pub const STATUS_BUSY: &str = "busy";
/// The registry's status of a Claude whose turn ended while a command it
/// started still runs in the background.
pub const STATUS_SHELL: &str = "shell";
pub const STATUS_IDLE: &str = "idle";
pub const STATUS_ENDED: &str = "ended";
/// A Stop is being carried out: Claude may run for two more seconds.
pub const STATUS_STOPPING: &str = "stopping";

const STOPPED_AWAY: &str =
    "This session stopped while the connection was away. Open it again from the sidebar.";

/// What the keeper of a plain Claude says of it, a `key=value` a line.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StateFile {
    /// The session Claude shows now; before Claude registered, the one it
    /// was started for.
    pub session: String,
    /// `starting`, the status of Claude's registry file (`busy`, `idle`),
    /// or `ended`.
    pub status: String,
    /// The registry's `statusUpdatedAt` in milliseconds, 0 when unknown.
    pub since: u64,
    pub tabs: usize,
    /// Claude's pid, 0 until it started: the one with the registry file,
    /// which is the program the keeper started or a process below it.
    pub pid: i32,
    pub keeper: i32,
    pub folder: PathBuf,
    pub program: PathBuf,
    pub launcher: PathBuf,
    /// How the launcher was asked to start Claude: `new`, `fork`, `resume`.
    pub mode: String,
    /// The session a copy was made from, while the copy may have no message
    /// of its own.
    pub source: String,
    /// What tells this boot of the host from others, at the keeper's start.
    pub boot: String,
    pub started: u64,
    /// The status from before `ended`, for a Claude that was told to end:
    /// the host going down tells it so, and then this says whether it
    /// worked. Empty otherwise.
    pub last: String,
    /// When a tab was last connected (Unix seconds), 0 when none ever was:
    /// now and then while one is, and when the last one leaves.
    pub seen: u64,
    /// The keeper's `CLAUDE_CONFIG_DIR`, empty without one, which a keeper
    /// that starts the session again gets: Claude's registry files are
    /// there. `None` in the file of a keeper that didn't say.
    pub config: Option<String>,
}

impl StateFile {
    pub fn text(&self) -> String {
        format!(
            "session={}\nstatus={}\nsince={}\ntabs={}\npid={}\nkeeper={}\nfolder={}\n\
             program={}\nlauncher={}\nmode={}\nsource={}\nboot={}\nstarted={}\nlast={}\n\
             seen={}\n{}",
            self.session,
            self.status,
            self.since,
            self.tabs,
            self.pid,
            self.keeper,
            self.folder.display(),
            self.program.display(),
            self.launcher.display(),
            self.mode,
            self.source,
            self.boot,
            self.started,
            self.last,
            self.seen,
            self.config
                .as_ref()
                .map(|config| format!("config={config}\n"))
                .unwrap_or_default()
        )
    }

    /// The folder of the registry files of this keeper's Claude.
    fn registry_folder(&self) -> Option<PathBuf> {
        match self.config.as_deref() {
            Some("") => default_registry_folder(),
            Some(config) => Some(Path::new(config).join("sessions")),
            None => registry_folder(),
        }
    }

    /// Whether Claude worked when the file was last written: in a turn, or
    /// with a command of an ended turn still running in the background
    /// (the registry's "shell"; Claude Code moves a command there after two
    /// minutes), which went down with it.
    pub fn worked(&self) -> bool {
        let worked = |status: &str| status == STATUS_BUSY || status == STATUS_SHELL;
        worked(&self.status) || (self.status == STATUS_ENDED && worked(&self.last))
    }

    pub fn parse(text: &str) -> Result<StateFile> {
        let mut state = StateFile::default();
        for line in text.lines() {
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            match key {
                "session" => state.session = value.to_string(),
                "status" => state.status = value.to_string(),
                "since" => state.since = value.parse().context("since")?,
                "tabs" => state.tabs = value.parse().context("the tab count")?,
                "pid" => state.pid = value.parse().context("Claude's pid")?,
                "keeper" => state.keeper = value.parse().context("the keeper's pid")?,
                "folder" => state.folder = value.into(),
                "program" => state.program = value.into(),
                "launcher" => state.launcher = value.into(),
                "mode" => state.mode = value.to_string(),
                "source" => state.source = value.to_string(),
                "boot" => state.boot = value.to_string(),
                "started" => state.started = value.parse().context("the start time")?,
                "last" => state.last = value.to_string(),
                "seen" => state.seen = value.parse().context("seen")?,
                "config" => state.config = Some(value.to_string()),
                // A later version's.
                _ => {}
            }
        }
        anyhow::ensure!(
            valid_id(&state.session) && state.keeper > 0,
            "not a keeper's state"
        );
        Ok(state)
    }

    pub fn read(path: &Path) -> Result<StateFile> {
        let text =
            fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        StateFile::parse(&text).with_context(|| format!("reading {}", path.display()))
    }
}

/// Writes `text` to `path` in one step: what reads it sees the old file or
/// the new one.
pub fn write_whole(path: &Path, text: &str) -> Result<()> {
    let temporary = path.with_extension(format!("{}.tmp", std::process::id()));
    let written = fs::File::create(&temporary)
        .and_then(|mut file| file.write_all(text.as_bytes()))
        .and_then(|()| fs::rename(&temporary, path));
    if written.is_err() {
        // What a full disk left of it.
        fs::remove_file(&temporary).ok();
    }
    written.with_context(|| format!("writing {}", path.display()))
}

/// What Claude Code says of a running Claude in `<config>/sessions/<pid>.json`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Registry {
    pub session: String,
    pub status: String,
    /// `statusUpdatedAt` in milliseconds, 0 when the file has none.
    pub since: u64,
    /// `startedAt` in milliseconds, 0 when the file has none.
    pub started: u64,
    /// A Claude someone talks to in a terminal (`kind` `interactive`,
    /// `entrypoint` `cli`), as the launcher starts it. The others are those
    /// a session starts itself: `claude -p` from a hook or a tool call.
    pub in_terminal: bool,
}

/// How far below the program a keeper started its Claude may run. The
/// sidebar takes a Claude for a kept one when the keeper is among its
/// parents within one level more.
const CLAUDE_DEPTH: usize = 3;

impl Registry {
    fn parse(text: &str) -> Option<Registry> {
        let value: serde_json::Value = serde_json::from_str(text).ok()?;
        let session = value.get("sessionId")?.as_str()?;
        // The id goes into file names and command lines.
        if !valid_id(session) {
            return None;
        }
        let status = value
            .get("status")
            .and_then(|status| status.as_str())
            .filter(|status| {
                !status.is_empty() && status.chars().all(|character| character.is_ascii_graphic())
            })
            .unwrap_or(STATUS_STARTING);
        let time = |key: &str| {
            value.get(key).map_or(0, |time| {
                time.as_u64()
                    .or_else(|| time.as_f64().map(|time| time as u64))
                    .unwrap_or(0)
            })
        };
        let text = |key: &str| value.get(key).and_then(|text| text.as_str());
        Some(Registry {
            session: session.to_string(),
            status: status.to_string(),
            since: time("statusUpdatedAt"),
            started: time("startedAt"),
            in_terminal: text("kind") == Some("interactive") && text("entrypoint") == Some("cli"),
        })
    }

    /// The registry file of the Claude that the program `program` of a
    /// keeper runs, with Claude's pid; the keeper started the program at
    /// `since` (Unix milliseconds). It is the program's own, or, while the
    /// program has none, that of a process below it: Claude Code 2.1.332
    /// starts itself again as a child when its first "turn on Code Mode"
    /// dialog is answered, and from then on the child runs the session and
    /// writes the file. Below it are the Claudes the session starts itself,
    /// see `nearest`.
    pub fn of_program(folder: &Path, program: i32, since: u64) -> Option<(i32, Registry)> {
        // A Claude from before a boot can have left a file under a pid the
        // program has now.
        let of_this_start =
            |registry: &Registry| registry.started == 0 || registry.started + OLDER_BY >= since;
        if let Some(registry) = Registry::read_in(folder, program).filter(of_this_start) {
            return Some((program, registry));
        }
        let registered = fs::read_dir(folder).ok()?.flatten().filter_map(|file| {
            let pid: i32 = file.file_name().to_str()?.strip_suffix(".json")?.parse().ok()?;
            Some(pid).filter(|pid| *pid > 0)
        });
        let below = registered.filter_map(|pid| {
            let levels = levels_below(pid, program, parent_of)?;
            let registry = Registry::read_in(folder, pid).filter(of_this_start)?;
            Some((levels, pid, registry))
        });
        nearest(below)
    }

    /// The registry file of the Claude with `pid` in `folder`; `None`
    /// without one, as before Claude wrote it and after it ended, and for
    /// one half written.
    pub fn read_in(folder: &Path, pid: i32) -> Option<Registry> {
        if pid <= 0 {
            return None;
        }
        let text = fs::read_to_string(folder.join(format!("{pid}.json"))).ok()?;
        Registry::parse(&text)
    }

    /// Whether Claude was idle for `limit` at `now` (Unix milliseconds).
    pub fn idle_for(&self, limit: Duration, now: u64) -> bool {
        self.status == STATUS_IDLE
            && self.since > 0
            && u128::from(now.saturating_sub(self.since)) >= limit.as_millis()
    }
}

/// How many levels `pid` runs below `program`, when `program` is among its
/// parents `CLAUDE_DEPTH` levels up at most.
fn levels_below(pid: i32, program: i32, parent_of: impl Fn(i32) -> Option<i32>) -> Option<usize> {
    let mut pid = pid;
    for level in 1..=CLAUDE_DEPTH {
        match parent_of(pid) {
            Some(parent) if parent == program => return Some(level),
            Some(parent) if parent > 1 => pid = parent,
            _ => return None,
        }
    }
    None
}

/// Of the Claudes below a program, each with its level and pid, the one
/// that runs the keeper's session: one in a terminal, the nearest to the
/// program, and of several at a level the one that started first. The
/// session's own Claudes run below it and come and go: any `claude` a tool
/// call starts.
fn nearest(below: impl Iterator<Item = (usize, i32, Registry)>) -> Option<(i32, Registry)> {
    below
        .filter(|(_, _, registry)| registry.in_terminal)
        .min_by_key(|(levels, pid, registry)| (*levels, registry.started, *pid))
        .map(|(_, pid, registry)| (pid, registry))
}

/// The parent of the process `pid`.
#[cfg(target_os = "macos")]
fn parent_of(pid: i32) -> Option<i32> {
    // SAFETY: the kernel writes a `proc_bsdinfo` into a buffer of its size;
    // all zeroes is one.
    let info = unsafe {
        let mut info = std::mem::zeroed::<libc::proc_bsdinfo>();
        let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
        let written = libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            0,
            std::ptr::from_mut(&mut info).cast(),
            size,
        );
        (written == size).then_some(info)
    }?;
    i32::try_from(info.pbi_ppid).ok()
}

/// The parent of the process `pid`.
#[cfg(not(target_os = "macos"))]
fn parent_of(pid: i32) -> Option<i32> {
    parent_in_stat(&fs::read_to_string(format!("/proc/{pid}/stat")).ok()?)
}

/// The parent in the text of `/proc/<pid>/stat`: `<pid> (<name>) <state>
/// <parent> ...`, where the name may have spaces and brackets of its own.
#[cfg(any(test, not(target_os = "macos")))]
fn parent_in_stat(stat: &str) -> Option<i32> {
    let (_, after_name) = stat.rsplit_once(')')?;
    after_name.split_whitespace().nth(1)?.parse().ok()
}

/// The folder of Claude Code's registry files, by this process's
/// environment.
pub fn registry_folder() -> Option<PathBuf> {
    match std::env::var_os("CLAUDE_CONFIG_DIR").filter(|path| !path.is_empty()) {
        Some(config) => Some(PathBuf::from(config).join("sessions")),
        None => default_registry_folder(),
    }
}

fn default_registry_folder() -> Option<PathBuf> {
    Some(PathBuf::from(std::env::var_os("HOME")?).join(".claude").join("sessions"))
}

/// What tells this boot of the host from the one before, empty when the
/// system doesn't say. A file `boot-id` in zed-term's folder says it in
/// place of the system, with the time of the boot as its modification
/// time: tests that kill every process of a home play a boot with it.
pub fn boot_id() -> String {
    if let Some(given) = files::boot_file().and_then(|path| fs::read_to_string(path).ok()) {
        return given.lines().next().unwrap_or_default().trim().to_string();
    }
    match fs::read_to_string("/proc/sys/kernel/random/boot_id") {
        Ok(text) => text.trim().to_string(),
        Err(_) => sysctl("kern.bootsessionuuid").unwrap_or_default(),
    }
}

/// How long the host is up.
fn uptime() -> Option<Duration> {
    if let Some(booted) = files::boot_file()
        .and_then(|path| fs::metadata(path).ok())
        .and_then(|given| given.modified().ok())
    {
        return Some(SystemTime::now().duration_since(booted).unwrap_or_default());
    }
    if let Ok(text) = fs::read_to_string("/proc/uptime") {
        let seconds: f64 = text.split_whitespace().next()?.parse().ok()?;
        return Some(Duration::from_secs_f64(seconds.max(0.0)));
    }
    // macOS: `{ sec = 1764000000, usec = 0 } Wed Nov 25 ...`.
    let booted = sysctl("kern.boottime")?;
    let seconds: u64 = booted
        .split("sec = ")
        .nth(1)?
        .split(',')
        .next()?
        .trim()
        .parse()
        .ok()?;
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .ok()?
        .as_secs();
    Some(Duration::from_secs(now.saturating_sub(seconds)))
}

#[allow(
    clippy::disallowed_methods,
    reason = "zed-term runs without an async runtime; `sysctl` answers at once"
)]
fn sysctl(name: &str) -> Option<String> {
    // A login over SSH may have no /usr/sbin in its PATH.
    ["sysctl", "/usr/sbin/sysctl"].iter().find_map(|program| {
        let output = std::process::Command::new(program)
            .args(["-n", name])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .ok()?;
        let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
        (output.status.success() && !text.is_empty()).then_some(text)
    })
}

/// What a state file tells of its keeper.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Found {
    /// The keeper runs.
    Alive,
    /// The keeper went down with the host: its session can start again
    /// under its name.
    Recoverable,
    /// The keeper ended in this boot, or too long ago: the file says
    /// nothing, and goes once it is `STALE_AFTER` old.
    Stale,
}

/// `boot` is this boot's identifier and `age` the time since the file
/// changed. A keeper that ended in this boot without taking its file away
/// was killed, or its Claude ended with an error: nothing brings that back
/// by itself. A file that says `ended` comes back only with a status from
/// before the end: its Claude was told to end moments before the keeper
/// went down, as a host that goes down does it; one that ended with an
/// error has none. A session that was being stopped stays stopped.
fn classify(state: &StateFile, keeper_runs: bool, boot: &str, age: Duration) -> Found {
    if keeper_runs {
        Found::Alive
    } else if !boot.is_empty()
        && !state.boot.is_empty()
        && state.boot != boot
        && age <= RECOVERABLE_FOR
        && state.status != STATUS_STOPPING
        && (state.status != STATUS_ENDED || !state.last.is_empty())
    {
        Found::Recoverable
    } else {
        Found::Stale
    }
}

struct Entry {
    name: String,
    path: PathBuf,
    state: StateFile,
    found: Found,
    /// When the file was written, and how long ago that is.
    modified: SystemTime,
    age: Duration,
    /// For a keeper that runs: what its Claude says of itself stands
    /// still, see `stands_still`.
    settled: bool,
}

/// Whether a Claude's registry file tells for now which session it shows:
/// it was `read` whole, and `changed` at least `REGISTRY_SETTLES` ago.
/// Without a file Claude hasn't said anything yet, and its keeper answers
/// by the session it started it for.
fn stands_still(read: bool, changed: Option<Duration>) -> bool {
    match changed {
        Some(ago) => read && ago >= REGISTRY_SETTLES,
        None => true,
    }
}

/// Reads the state files in `folder`, and removes the stale ones that are
/// old enough.
fn scan(folder: &Path) -> Result<Vec<Entry>> {
    let boot = boot_id();
    let mut entries = Vec::new();
    let files = fs::read_dir(folder).with_context(|| format!("reading {}", folder.display()))?;
    for file in files {
        let file = file.with_context(|| format!("reading {}", folder.display()))?;
        // Locks, environments and files being written have a dot.
        let Some(name) = file.file_name().to_str().map(str::to_string) else {
            continue;
        };
        if !valid_id(&name) {
            continue;
        }
        let path = file.path();
        // Gone since: its keeper ended.
        let Ok(modified) = fs::metadata(&path).and_then(|metadata| metadata.modified()) else {
            continue;
        };
        let age = SystemTime::now()
            .duration_since(modified)
            .unwrap_or_default();
        let Ok(mut state) = StateFile::read(&path) else {
            if age > RECOVERABLE_FOR {
                remove_unchanged(&path, modified)?;
            }
            continue;
        };
        let found = classify(&state, keeper_runs(&name, &state), &boot, age);
        let mut settled = true;
        match found {
            Found::Stale => {
                if age > STALE_AFTER {
                    remove_unchanged(&path, modified)?;
                    continue;
                }
            }
            // The keeper writes what Claude says up to a second later, and
            // a session a `/clear` just made is looked for by then.
            // The file names Claude's own pid, see `Registry::of_program`.
            Found::Alive if runs(&state) => {
                let registry = state.registry_folder();
                let said = registry
                    .as_ref()
                    .and_then(|folder| Registry::read_in(folder, state.pid));
                let changed = registry
                    .as_ref()
                    .and_then(|folder| fs::metadata(folder.join(format!("{}.json", state.pid))).ok())
                    .and_then(|file| file.modified().ok())
                    .map(|at| SystemTime::now().duration_since(at).unwrap_or_default());
                settled = stands_still(said.is_some(), changed);
                if let Some(registry) = said {
                    state.session = registry.session;
                }
            }
            Found::Alive | Found::Recoverable => {}
        }
        entries.push(Entry {
            name,
            path,
            state,
            found,
            modified,
            age,
            settled,
        });
    }
    Ok(entries)
}

/// Whether the Claude of a keeper that runs does too: one that ended, or
/// that a Stop ends, is none to connect to.
fn runs(state: &StateFile) -> bool {
    state.status != STATUS_ENDED && state.status != STATUS_STOPPING
}

/// Removes the state files of keepers that don't run any more and name
/// `session`, but for the keeper `kept`: a session that starts under one
/// keeper, or is stopped, isn't brought back after a boot by the file an
/// earlier keeper of it left.
fn forget_dead(entries: &[Entry], session: &str, kept: Option<&str>) -> Result<()> {
    for entry in entries {
        if entry.found != Found::Alive
            && entry.state.session == session
            && kept != Some(entry.name.as_str())
        {
            remove_unchanged(&entry.path, entry.modified)?;
        }
    }
    Ok(())
}

/// What a keeper that carries out a Stop of `session` calls, see
/// `forget_dead`.
pub fn forget_dead_keepers_of(session: &str, kept: &str) -> Result<()> {
    forget_dead(&scan(&files::claude_folder()?)?, session, Some(kept))
}

/// Whether the keeper a state file names runs: its pid may be another
/// program's after a boot, which doesn't hold the keeper's lock.
fn keeper_runs(name: &str, state: &StateFile) -> bool {
    // SAFETY: signal 0 only checks whether the process exists.
    let runs = unsafe { libc::kill(state.keeper, 0) } == 0
        || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM);
    runs && Files::of(name).is_ok_and(|files| attach::keeper_runs(&files.lock))
}

/// Removes a state file, and the environment beside it, that nobody wrote
/// since it was read: a keeper that starts under a recoverable name writes
/// it again.
fn remove_unchanged(path: &Path, modified: SystemTime) -> Result<()> {
    let unchanged = fs::metadata(path)
        .and_then(|metadata| metadata.modified())
        .is_ok_and(|now| now == modified);
    if unchanged {
        remove_if_there(path)?;
        remove_if_there(&path.with_extension("env"))?;
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// A new session.
    New,
    /// A copy of the session `--from` names.
    Fork,
    /// A click on a session.
    Open,
    /// A tab whose connection dropped and came back.
    Again,
    /// Tabs that come back by themselves, as when Zed starts.
    Back,
    Reopen,
}

impl Mode {
    pub fn parse(text: &str) -> Result<Mode> {
        match text {
            "new" => Ok(Mode::New),
            "fork" => Ok(Mode::Fork),
            "open" => Ok(Mode::Open),
            "again" => Ok(Mode::Again),
            "back" => Ok(Mode::Back),
            "reopen" => Ok(Mode::Reopen),
            other => anyhow::bail!("claude doesn't take {other:?}"),
        }
    }
}

pub struct Options {
    pub mode: Mode,
    pub session: String,
    pub install: String,
    pub process: String,
    pub tab: String,
    pub launcher: PathBuf,
    pub take: bool,
    pub scrollback: Option<usize>,
    pub from: Option<String>,
    pub title: Option<String>,
}

/// What a tab does for a session, after the keepers it tries first.
#[derive(Debug, PartialEq, Eq)]
enum Then {
    /// Starts the keeper of this name again.
    Recover(String),
    /// Starts a keeper under a new name.
    Start,
    /// Says that the session stopped.
    Note,
    /// Ends, which closes the tab.
    Close,
}

/// The keepers whose Claude shows `session`, to connect to in turn, and
/// what to do when none takes the tab.
fn plan(mode: Mode, session: &str, entries: &[Entry]) -> (Vec<String>, Then) {
    let of_session = |found: Found| {
        entries
            .iter()
            .filter(move |entry| entry.found == found && entry.state.session == session)
    };
    // A keeper whose Claude ended runs for a moment more.
    let running = of_session(Found::Alive)
        .filter(|entry| runs(&entry.state))
        .map(|entry| entry.name.clone())
        .collect();
    let then = match of_session(Found::Recoverable).next() {
        Some(entry) => Then::Recover(entry.name.clone()),
        None => match mode {
            Mode::New | Mode::Fork | Mode::Open => Then::Start,
            Mode::Again => Then::Note,
            Mode::Back | Mode::Reopen => Then::Close,
        },
    };
    (running, then)
}

/// What the launcher gets to start the session of a recoverable state file
/// again; `up` is how long the host is up, and `age` how long ago the file
/// was written.
fn recover_program(state: &StateFile, up: Option<Duration>, age: Duration) -> Vec<String> {
    let mut program = vec![
        "resume".to_string(),
        state.session.clone(),
        "--saved-env".to_string(),
    ];
    if state.worked() && age <= CUT_OFF_FOR && up.is_some_and(|up| up < CUT_OFF_SAID_FOR) {
        program.push("--continue".to_string());
    }
    if !state.source.is_empty() {
        program.extend(["--fork-of".to_string(), state.source.clone()]);
    }
    program
}

/// `zed-term claude <mode> <session id> ...`: shows the session in this
/// tab, through the keeper that runs it, or one it starts.
pub fn open(options: Options) -> Result<()> {
    anyhow::ensure!(
        valid_id(&options.session),
        "not a session's id: {:?}",
        options.session
    );
    let from = options.from.as_deref().unwrap_or_default();
    if options.mode == Mode::Fork {
        anyhow::ensure!(valid_id(from), "fork takes --from <session id>");
    }
    let folder = files::claude_folder()?;
    // Everything that starts this session holds this lock meanwhile: two
    // Macs that open it at once start one Claude.
    let mut lock = Some(SessionLock::take(&folder, &options.session)?);
    let here = std::env::current_exe().context("finding this program")?;
    let told = |what: &str| tell(&format!("{:?} {}: {what}", options.mode, options.session));
    // A new session's id is no keeper's, but for one started ahead of the
    // click, which says so in its file from its start. Any other session
    // may be the one a keeper just went on to with `/clear`, or goes on to
    // in a moment, while its file still names the one before: every keeper
    // that runs is asked, and while a registry file hasn't settled the tab
    // looks again, before it starts a second Claude for the session or
    // gives up.
    let asks_all = !matches!(options.mode, Mode::New | Mode::Fork);
    let began = Instant::now();
    let (entries, then) = loop {
        let entries = scan(&folder)?;
        let (running, then) = plan(options.mode, &options.session, &entries);
        let live = |entry: &&Entry| entry.found == Found::Alive && runs(&entry.state);
        let named = |entry: &&Entry| running.contains(&entry.name);
        for entry in entries.iter().filter(live).filter(named) {
            let name = &entry.name;
            if entry.state.program != here && is_program(&entry.state.program) {
                // The program that keeps it speaks its version. It can't
                // look on: its tab ends as with a dropped connection when
                // the keeper shows another session by now.
                told(&format!("shown through {name} by {}", entry.state.program.display()));
                drop(lock.take());
                let error = std::process::Command::new(&entry.state.program)
                    .args(attach_arguments(&options, name))
                    .exec();
                return Err(error)
                    .with_context(|| format!("running {}", entry.state.program.display()));
            }
            let accepted = || {
                told(&format!("shown through {name}"));
                drop(lock.take());
            };
            // Another session by now, or the keeper just ended: the next.
            if let Missed::Refused(reason) = attach::show(tab_of(&options, name), accepted)? {
                drop(lock.take());
                attach::note(Kind::ClaudePlain, &reason);
            }
        }
        // A keeper that carries out a Stop of this session, or ends one
        // no tab took in time, has a Claude with this session's id for up
        // to two more seconds: a new one starts after it.
        let stopping = entries.iter().any(|entry| {
            entry.found == Found::Alive
                && entry.state.status == STATUS_STOPPING
                && entry.state.session == options.session
        }) && began.elapsed() < KEEPER_WAIT;
        if stopping {
            std::thread::sleep(Duration::from_millis(50));
            continue;
        }
        if !asks_all {
            break (entries, then);
        }
        for entry in entries.iter().filter(live).filter(|entry| !named(entry)) {
            let name = &entry.name;
            let accepted = || {
                told(&format!("shown through {name}, whose file named another session"));
                drop(lock.take());
            };
            // A keeper of another version, which `Refused` tells, is left
            // to say in its file what it shows.
            let _: Missed = attach::show(tab_of(&options, name), accepted)?;
        }
        let unsettled = entries.iter().filter(live).any(|entry| !entry.settled);
        if !unsettled || began.elapsed() >= LOOKS_AGAIN_FOR {
            break (entries, then);
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    let looked = entries
        .iter()
        .filter(|entry| entry.found == Found::Alive)
        .map(|entry| {
            let settled = if entry.settled { "" } else { ", not settled" };
            format!("{} shows {}{settled}", entry.name, entry.state.session)
        })
        .collect::<Vec<_>>()
        .join("; ");
    told(&format!(
        "{then:?} after {} ms; keepers that run: {}",
        began.elapsed().as_millis(),
        if looked.is_empty() { "none" } else { &looked }
    ));

    let size = attach::tty_size();
    let mut seen = 0;
    let mut config = None;
    let (name, program_folder, launcher, program) = match then {
        Then::Recover(name) => {
            let Some(entry) = entries.iter().find(|entry| entry.name == name) else {
                anyhow::bail!("no state of {name}");
            };
            let launcher = if entry.state.launcher.is_file() {
                entry.state.launcher.clone()
            } else {
                options.launcher.clone()
            };
            let program = recover_program(&entry.state, uptime(), entry.age);
            seen = entry.state.seen;
            config = entry.state.config.as_deref();
            forget_dead(&entries, &options.session, Some(&name))?;
            (name, entry.state.folder.clone(), launcher, program)
        }
        Then::Start => {
            let program = match options.mode {
                Mode::New => vec!["new".to_string(), options.session.clone()],
                Mode::Fork => vec![
                    "fork".to_string(),
                    options.session.clone(),
                    from.to_string(),
                ],
                _ => vec!["resume".to_string(), options.session.clone()],
            };
            let folder = std::env::current_dir().context("reading the folder")?;
            forget_dead(&entries, &options.session, None)?;
            (new_name(), folder, options.launcher.clone(), program)
        }
        Then::Note => {
            drop(lock.take());
            attach::note(Kind::ClaudePlain, STOPPED_AWAY);
        }
        Then::Close => return Ok(()),
    };
    let files = Files::of(&name)?;
    let started = start(
        &files,
        &Keep {
            name: &name,
            folder: &program_folder,
            size,
            scrollback: options.scrollback,
            session: &options.session,
            launcher: &launcher,
            title: options.title.as_deref(),
            expire: None,
            seen,
            config,
            program: &program,
        },
    );
    drop(lock.take());
    if let Err(error) = started {
        attach::note(
            Kind::ClaudePlain,
            &format!("{error:#}; its log is {}.", files.log.display()),
        );
    }
    let deadline = Instant::now() + KEEPER_WAIT;
    loop {
        if let Missed::Refused(reason) = attach::show(tab_of(&options, &name), || {})? {
            attach::note(Kind::ClaudePlain, &reason);
        }
        // A keeper that ends turns the tab away: Claude, or its launcher,
        // ended as soon as it started.
        let ended = !attach::keeper_runs(&files.lock);
        if ended || Instant::now() > deadline {
            attach::note(
                Kind::ClaudePlain,
                &format!(
                    "{}; the log of its keeper is {}.",
                    if ended {
                        "Claude ended as soon as it started"
                    } else {
                        "The session's keeper didn't take this tab"
                    },
                    files.log.display()
                ),
            );
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

pub struct Ahead {
    pub session: String,
    pub launcher: PathBuf,
    pub size: Size,
    /// Seconds a tab has to connect in.
    pub expire: u64,
    pub scrollback: Option<usize>,
    pub title: Option<String>,
}

/// `zed-term claude ahead <session id> ...`: starts a new session before
/// the click that opens it, behind the lock the click's tab takes, so that
/// a click that comes before the keeper is up finds it. Prints `started
/// <name>`, or `kept <name>` for a session that runs.
pub fn ahead(options: Ahead) -> Result<()> {
    anyhow::ensure!(
        valid_id(&options.session),
        "not a session's id: {:?}",
        options.session
    );
    let folder = files::claude_folder()?;
    let lock = SessionLock::take(&folder, &options.session)?;
    let entries = scan(&folder)?;
    let (running, _) = plan(Mode::New, &options.session, &entries);
    if let Some(name) = running.first() {
        println!("kept {name}");
        return Ok(());
    }
    forget_dead(&entries, &options.session, None)?;
    let name = new_name();
    let program = ["new".to_string(), options.session.clone()];
    start(
        &Files::of(&name)?,
        &Keep {
            name: &name,
            folder: &std::env::current_dir().context("reading the folder")?,
            size: options.size,
            scrollback: options.scrollback,
            session: &options.session,
            launcher: &options.launcher,
            title: options.title.as_deref(),
            expire: Some(options.expire),
            seen: 0,
            config: None,
            program: &program,
        },
    )?;
    drop(lock);
    println!("started {name}");
    Ok(())
}

/// `zed-term claude-recover`: after a boot, starts the sessions again that
/// worked, or that a tab showed, when the host went down. Without a tab:
/// the tabs that come back find them.
pub fn recover() -> Result<()> {
    let folder = files::claude_folder()?;
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |since| since.as_secs());
    for entry in scan(&folder)? {
        if !wanted_back(&entry, now) {
            continue;
        }
        let session = &entry.state.session;
        match recover_one(&folder, &entry.name, session) {
            Ok(Some(busy)) => println!(
                "recovered {session} {} {}",
                entry.name,
                if busy { STATUS_BUSY } else { STATUS_IDLE }
            ),
            // A tab was first.
            Ok(None) => {}
            Err(error) => println!("failed {session} {error:#}"),
        }
    }
    Ok(())
}

/// The sessions the boot script brings back: those that worked, and the
/// idle ones a tab showed within `SEEN_FOR` of `now` (Unix seconds). An idle
/// session no tab showed for longer stays down until someone opens it.
fn wanted_back(entry: &Entry, now: u64) -> bool {
    let state = &entry.state;
    let seen = state.seen > 0 && now.saturating_sub(state.seen) <= SEEN_FOR.as_secs();
    entry.found == Found::Recoverable && (state.worked() || state.tabs > 0 || seen)
}

/// Starts the keeper `name` again for `session`, and says whether the
/// session worked when the host went down; `None` when it runs by now.
fn recover_one(folder: &Path, name: &str, session: &str) -> Result<Option<bool>> {
    let _lock = SessionLock::take(folder, session)?;
    let entries = scan(folder)?;
    let (running, then) = plan(Mode::Back, session, &entries);
    let entry = entries.iter().find(|entry| entry.name == name);
    let (Some(entry), true) = (entry, running.is_empty() && then == Then::Recover(name.into()))
    else {
        return Ok(None);
    };
    anyhow::ensure!(
        entry.state.launcher.is_file(),
        "no launcher at {}",
        entry.state.launcher.display()
    );
    forget_dead(&entries, session, Some(name))?;
    let program = recover_program(&entry.state, uptime(), entry.age);
    start(
        &Files::of(name)?,
        &Keep {
            name,
            folder: &entry.state.folder,
            // The first tab that is drawn gives its size.
            size: Size::default(),
            scrollback: None,
            session,
            launcher: &entry.state.launcher,
            title: None,
            expire: None,
            seen: entry.state.seen,
            config: entry.state.config.as_deref(),
            program: &program,
        },
    )?;
    Ok(Some(entry.state.worked()))
}

/// Notes in `log/claude.log` what a tab did for a session: the keeper it
/// went to, or why it started one or gave up. Nothing else tells afterwards
/// why a tab closed.
fn tell(line: &str) {
    if let Ok(folder) = files::claude_folder()
        && let Some(state) = folder.parent()
    {
        crate::turn::log_to(&state.join("log").join("claude.log"), line);
    }
}

fn new_name() -> String {
    format!("claude-{}", uuid::Uuid::new_v4())
}

fn is_program(path: &Path) -> bool {
    fs::metadata(path)
        .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
}

fn tab_of(options: &Options, name: &str) -> attach::Options {
    attach::Options {
        id: name.to_string(),
        install: options.install.clone(),
        process: options.process.clone(),
        tab: options.tab.clone(),
        new: false,
        take: options.take,
        again: options.mode == Mode::Again,
        scrollback: None,
        pass_exit: true,
        kind: Kind::ClaudePlain,
        title: options.title.clone(),
        program: Vec::new(),
        session: options.session.clone(),
    }
}

/// The same tab as `tab_of`, for the `attach` of another program file.
fn attach_arguments(options: &Options, name: &str) -> Vec<String> {
    let mut arguments: Vec<String> = [
        "attach",
        name,
        "--install",
        &options.install,
        "--process",
        &options.process,
        "--tab",
        &options.tab,
        "--session",
        &options.session,
        "--kind",
        Kind::ClaudePlain.name(),
        "--pass-exit",
    ]
    .map(str::to_string)
    .into();
    if options.take {
        arguments.push("--take".into());
    }
    if options.mode == Mode::Again {
        arguments.push("--again".into());
    }
    if let Some(title) = &options.title {
        arguments.extend(["--title".to_string(), title.clone()]);
    }
    arguments
}

/// A keeper to start for a plain Claude.
struct Keep<'a> {
    name: &'a str,
    folder: &'a Path,
    size: Size,
    scrollback: Option<usize>,
    session: &'a str,
    launcher: &'a Path,
    title: Option<&'a str>,
    /// Seconds a tab has to connect in.
    expire: Option<u64>,
    /// When a tab last showed the session, for one that starts again.
    seen: u64,
    /// The `CLAUDE_CONFIG_DIR` the session first started with, for one that
    /// starts again: empty for none, `None` for this process's own.
    config: Option<&'a str>,
    /// What the launcher gets: the mode and its arguments.
    program: &'a [String],
}

impl Keep<'_> {
    /// What `zed-term keep` takes for it.
    fn arguments(&self) -> Vec<OsString> {
        let size = self.size;
        let mut arguments: Vec<OsString> = vec![self.name.into(), self.folder.into()];
        arguments.extend(
            [size.columns, size.lines, size.width, size.height]
                .map(|number| OsString::from(number.to_string())),
        );
        arguments.extend(self.scrollback.map(|lines| OsString::from(lines.to_string())));
        arguments.extend(["--kind".into(), Kind::ClaudePlain.name().into()]);
        arguments.extend(["--session".into(), self.session.into()]);
        arguments.extend(["--launcher".into(), self.launcher.into()]);
        if let Some(title) = self.title {
            arguments.extend(["--title".into(), title.into()]);
        }
        if let Some(seconds) = self.expire {
            arguments.extend(["--expire".into(), seconds.to_string().into()]);
        }
        if self.seen > 0 {
            arguments.extend(["--seen".into(), self.seen.to_string().into()]);
        }
        arguments.push("--".into());
        arguments.extend(self.program.iter().map(OsString::from));
        arguments
    }
}

/// Starts the keeper and waits until it says in its state file that it
/// keeps the session, which it does before it starts Claude: from then on
/// whatever looks for the session finds it.
fn start(files: &Files, keep: &Keep) -> Result<()> {
    let mut keeper = attach::start_keeper(files, keep.arguments(), keep.config)?;
    let pid = keeper.id() as i32;
    let says_it_keeps = || {
        StateFile::read(&files.state)
            .is_ok_and(|state| state.keeper == pid && state.session == keep.session)
    };
    let deadline = Instant::now() + KEEPER_WAIT;
    loop {
        if says_it_keeps() {
            return Ok(());
        }
        let ended = keeper.try_wait().context("waiting for the keeper")?.is_some();
        if ended || Instant::now() >= deadline {
            // A keeper that is only slow would come up after the session's
            // lock went, beside the Claude another tab started by then: it
            // ends here, before the lock goes.
            if !ended {
                keeper.kill().context("ending the keeper")?;
                keeper.wait().context("waiting for the keeper")?;
            }
            if says_it_keeps() {
                remove_if_there(&files.state)?;
            }
            anyhow::bail!("The session's keeper didn't start");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// The lock of what starts a session, a file beside the state files that
/// goes when the lock does.
struct SessionLock {
    file: File,
    path: PathBuf,
}

impl SessionLock {
    fn take(folder: &Path, session: &str) -> Result<SessionLock> {
        let path = folder.join(format!("{session}.lock"));
        let deadline = Instant::now() + LOCK_WAIT;
        loop {
            let file = File::options()
                .create(true)
                .truncate(false)
                .write(true)
                .open(&path)
                .with_context(|| format!("opening {}", path.display()))?;
            // SAFETY: flock on a descriptor this process owns.
            while unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
                anyhow::ensure!(
                    Instant::now() < deadline,
                    "another tab that opens session {session} holds its lock"
                );
                std::thread::sleep(Duration::from_millis(20));
            }
            // The one that held it removed the file: a lock on a file nobody
            // else finds holds nobody off.
            let found = fs::metadata(&path).ok().map(|found| (found.dev(), found.ino()));
            let held = file.metadata().ok().map(|held| (held.dev(), held.ino()));
            if found.is_some() && found == held {
                return Ok(SessionLock { file, path });
            }
        }
    }
}

impl Drop for SessionLock {
    fn drop(&mut self) {
        // Before the lock goes with `file`: who waits for it looks for the
        // file again.
        if let Err(error) = remove_if_there(&self.path) {
            eprintln!("zed-term: {error:#}");
        }
        // SAFETY: flock on a descriptor this process owns.
        unsafe { libc::flock(self.file.as_raw_fd(), libc::LOCK_UN) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SESSION: &str = "0b4f9c1e-2d7a-4e7b-9c3a-6f1d2e3a4b5c";
    const OTHER: &str = "7a1c2d3e-4f50-4a6b-8c7d-9e0f1a2b3c4d";

    fn state(session: &str, status: &str) -> StateFile {
        StateFile {
            session: session.into(),
            status: status.into(),
            since: 1_764_000_000_000,
            tabs: 1,
            pid: 4242,
            keeper: 4241,
            folder: "/home/me/project".into(),
            program: "/home/me/.cache/zed-term/bin/zed-term-0123456789abcdef".into(),
            launcher: "/home/me/.cache/zed-claude/bin/launch.sh".into(),
            mode: "fork".into(),
            source: OTHER.into(),
            boot: "boot-one".into(),
            started: 1_764_000_000,
            last: String::new(),
            seen: 1_764_000_500,
            config: Some("/home/me/.claude-work".into()),
        }
    }

    fn entry(name: &str, session: &str, status: &str, found: Found) -> Entry {
        Entry {
            name: name.into(),
            path: PathBuf::from("/nowhere").join(name),
            state: state(session, status),
            found,
            modified: SystemTime::now(),
            age: Duration::ZERO,
            settled: true,
        }
    }

    fn test_folder(name: &str) -> PathBuf {
        let folder =
            std::env::temp_dir().join(format!("zed-term-test-{}-{name}", std::process::id()));
        fs::create_dir_all(&folder).unwrap();
        folder
    }

    #[test]
    fn a_state_file_reads_back() {
        let folder = test_folder("state");
        let path = folder.join("claude-0b4f9c1e-2d7a-4e7b-9c3a-6f1d2e3a4b5c");
        let state = state(SESSION, STATUS_BUSY);
        write_whole(&path, &state.text()).unwrap();
        assert_eq!(StateFile::read(&path).unwrap(), state);
        // Nothing is left of the write beside it.
        assert_eq!(fs::read_dir(&folder).unwrap().count(), 1);
        assert!(state.text().starts_with(&format!("session={SESSION}\nstatus=busy\n")));
        // A later version's lines are passed over; a file without a session
        // or a keeper isn't a state.
        let later = format!("{}future=1\n", state.text());
        assert_eq!(StateFile::parse(&later).unwrap(), state);
        assert!(state.text().ends_with("seen=1764000500\nconfig=/home/me/.claude-work\n"));
        // A keeper without a config folder of its own says so, and one of
        // a version before this says nothing.
        let mut plain = state.clone();
        plain.config = Some(String::new());
        assert!(plain.text().ends_with("config=\n"));
        assert_eq!(StateFile::parse(&plain.text()).unwrap(), plain);
        plain.config = None;
        assert!(plain.text().ends_with("seen=1764000500\n"));
        assert_eq!(StateFile::parse(&plain.text()).unwrap(), plain);
        assert_eq!(
            state.registry_folder(),
            Some(PathBuf::from("/home/me/.claude-work/sessions"))
        );
        assert!(StateFile::parse("status=idle\nkeeper=12\n").is_err());
        assert!(StateFile::parse(&format!("session={SESSION}\n")).is_err());
        fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn the_registry_file_tells_session_and_status() {
        let registry = Registry::parse(&format!(
            r#"{{"pid":4242,"sessionId":"{SESSION}","cwd":"/x","kind":"interactive","status":"busy","statusUpdatedAt":1764000000123}}"#
        ))
        .unwrap();
        assert_eq!(
            registry,
            Registry {
                session: SESSION.into(),
                status: "busy".into(),
                since: 1_764_000_000_123,
                started: 0,
                in_terminal: false,
            }
        );
        let in_terminal = |kind: &str, entrypoint: &str| {
            Registry::parse(&format!(
                r#"{{"sessionId":"{SESSION}","kind":"{kind}","entrypoint":"{entrypoint}"}}"#
            ))
            .unwrap()
            .in_terminal
        };
        assert!(in_terminal("interactive", "cli"));
        assert!(!in_terminal("interactive", "sdk-cli"));
        assert!(!in_terminal("bg", "cli"));
        let started = Registry::parse(&format!(
            r#"{{"sessionId":"{SESSION}","startedAt":1764000000456.0}}"#
        ));
        assert_eq!(started.unwrap().started, 1_764_000_000_456);
        // Before Claude says a status.
        let early = Registry::parse(&format!(r#"{{"sessionId":"{SESSION}"}}"#)).unwrap();
        assert_eq!((early.status.as_str(), early.since), (STATUS_STARTING, 0));
        assert_eq!(Registry::parse(r#"{"sessionId":"../../x"}"#), None);
        assert_eq!(Registry::parse(r#"{"sessionId":"#), None);
    }

    #[test]
    fn a_state_file_is_alive_recoverable_or_stale() {
        let hour = Duration::from_secs(3600);
        let busy = state(SESSION, STATUS_BUSY);
        assert_eq!(classify(&busy, true, "boot-one", hour), Found::Alive);
        // The keeper went down with the host.
        assert_eq!(classify(&busy, false, "boot-two", hour), Found::Recoverable);
        assert_eq!(
            classify(&state(SESSION, STATUS_STARTING), false, "boot-two", 7 * 24 * hour),
            Found::Recoverable
        );
        // It ended in this boot, too long ago, or its Claude ended with an
        // error.
        assert_eq!(classify(&busy, false, "boot-one", hour), Found::Stale);
        assert_eq!(
            classify(&busy, false, "boot-two", 7 * 24 * hour + Duration::from_secs(1)),
            Found::Stale
        );
        // A Stop was being carried out: it stays stopped.
        assert_eq!(
            classify(&state(SESSION, STATUS_STOPPING), false, "boot-two", hour),
            Found::Stale
        );
        let mut ended = state(SESSION, STATUS_ENDED);
        assert_eq!(classify(&ended, false, "boot-two", hour), Found::Stale);
        // Its Claude was told to end, and the keeper went down within the
        // moments its file stays: the host went down.
        ended.last = STATUS_BUSY.into();
        assert_eq!(classify(&ended, false, "boot-two", hour), Found::Recoverable);
        assert_eq!(classify(&ended, false, "boot-one", hour), Found::Stale);
        assert_eq!(classify(&ended, true, "boot-one", hour), Found::Alive);
        // A system that doesn't tell its boots apart recovers nothing.
        assert_eq!(classify(&busy, false, "", hour), Found::Stale);
        let mut unknown = busy;
        unknown.boot.clear();
        assert_eq!(classify(&unknown, false, "boot-two", hour), Found::Stale);
    }

    #[test]
    fn a_tab_attaches_recovers_or_starts() {
        let entries = [
            entry("claude-moved", OTHER, STATUS_IDLE, Found::Alive),
            entry("claude-runs", SESSION, STATUS_IDLE, Found::Alive),
            entry("claude-told-to-end", SESSION, STATUS_ENDED, Found::Alive),
            entry("claude-down", SESSION, STATUS_BUSY, Found::Recoverable),
            entry("claude-other-down", OTHER, STATUS_BUSY, Found::Recoverable),
        ];
        // A keeper that runs comes first, and a recoverable one before a
        // new one, for a click as for a tab that comes back.
        for mode in [Mode::New, Mode::Open, Mode::Again, Mode::Back, Mode::Reopen] {
            assert_eq!(
                plan(mode, SESSION, &entries),
                (
                    vec!["claude-runs".to_string()],
                    Then::Recover("claude-down".into())
                )
            );
        }
        // Nothing of the session: only a click and a new session start one.
        let others = &entries[..1];
        for (mode, then) in [
            (Mode::New, Then::Start),
            (Mode::Fork, Then::Start),
            (Mode::Open, Then::Start),
            (Mode::Again, Then::Note),
            (Mode::Back, Then::Close),
            (Mode::Reopen, Then::Close),
        ] {
            assert_eq!(plan(mode, SESSION, others), (Vec::new(), then));
        }
        // A keeper whose Claude was told to end isn't one to connect to.
        assert_eq!(
            plan(Mode::Open, SESSION, &entries[2..3]),
            (Vec::new(), Then::Start)
        );
        // One that went down right after is one to start again.
        let mut told = entry("claude-told", SESSION, STATUS_ENDED, Found::Recoverable);
        told.state.last = STATUS_IDLE.into();
        assert_eq!(
            plan(Mode::Back, SESSION, &[told]),
            (Vec::new(), Then::Recover("claude-told".into()))
        );
    }

    #[test]
    fn the_system_tells_its_boot_and_how_long_it_is_up() {
        // By `/proc` on Linux and by `sysctl` on macOS.
        assert!(!boot_id().is_empty());
        let up = uptime().unwrap();
        assert!(up > Duration::ZERO && up < Duration::from_secs(5 * 365 * 24 * 3600), "{up:?}");
        assert!(parent_of(std::process::id() as i32).is_some_and(|parent| parent > 1));
    }

    #[test]
    fn a_registry_file_settles_a_second_after_it_changed() {
        let ago = |millis: u64| Some(Duration::from_millis(millis));
        assert!(stands_still(true, ago(1000)));
        assert!(stands_still(true, ago(60_000)));
        // Claude just wrote it, as in a `/clear`, or is writing it.
        assert!(!stands_still(true, ago(0)));
        assert!(!stands_still(true, ago(999)));
        assert!(!stands_still(false, ago(60_000)));
        // Claude hasn't registered: its keeper knows what it started.
        assert!(stands_still(false, None));
    }

    #[test]
    fn a_command_in_the_background_counts_as_work() {
        let state = |status: &str, last: &str| StateFile {
            status: status.into(),
            last: last.into(),
            ..StateFile::default()
        };
        assert!(state(STATUS_BUSY, "").worked());
        assert!(state(STATUS_SHELL, "").worked());
        assert!(state(STATUS_ENDED, STATUS_SHELL).worked());
        assert!(!state("idle", "").worked());
        assert!(!state(STATUS_ENDED, "idle").worked());
    }

    #[test]
    fn a_recovered_session_goes_on_when_it_worked() {
        let minute = Some(Duration::from_secs(60));
        let fresh = Duration::from_secs(600);
        let mut down = state(SESSION, STATUS_BUSY);
        assert_eq!(
            recover_program(&down, minute, fresh),
            ["resume", SESSION, "--saved-env", "--continue", "--fork-of", OTHER]
        );
        // Opened hours after the boot, it only comes back.
        assert_eq!(
            recover_program(&down, Some(Duration::from_secs(2 * 3600)), fresh),
            ["resume", SESSION, "--saved-env", "--fork-of", OTHER]
        );
        assert_eq!(
            recover_program(&down, None, fresh),
            ["resume", SESSION, "--saved-env", "--fork-of", OTHER]
        );
        // So does one whose work was cut off more than two days ago.
        let hours = |hours: u64| Duration::from_secs(hours * 3600);
        assert!(recover_program(&down, minute, hours(48)).contains(&"--continue".to_string()));
        assert_eq!(
            recover_program(&down, minute, hours(48) + Duration::from_secs(1)),
            ["resume", SESSION, "--saved-env", "--fork-of", OTHER]
        );
        down.status = STATUS_IDLE.into();
        down.source.clear();
        assert_eq!(recover_program(&down, minute, fresh), ["resume", SESSION, "--saved-env"]);
        // Told to end as the host went down: what it did before counts.
        down.status = STATUS_ENDED.into();
        down.last = STATUS_BUSY.into();
        assert_eq!(
            recover_program(&down, minute, fresh),
            ["resume", SESSION, "--saved-env", "--continue"]
        );
        down.last = STATUS_IDLE.into();
        assert_eq!(recover_program(&down, minute, fresh), ["resume", SESSION, "--saved-env"]);
    }

    #[test]
    fn the_boot_script_brings_back_what_worked_or_a_tab_showed_this_week() {
        let now = 1_764_600_000;
        let day = 24 * 3600;
        let mut idle = entry("claude-idle", SESSION, STATUS_IDLE, Found::Recoverable);
        // The Mac whose tab showed it sleeps since yesterday: its tab's
        // connection dropped, and the keeper counted no tab when the host
        // went down.
        idle.state.tabs = 0;
        idle.state.seen = now - day;
        assert!(wanted_back(&idle, now));
        idle.state.seen = now - 7 * day;
        assert!(wanted_back(&idle, now));
        // No tab for more than a week, or never one: it stays down until
        // someone opens it.
        idle.state.seen = now - 7 * day - 1;
        assert!(!wanted_back(&idle, now));
        idle.state.seen = 0;
        assert!(!wanted_back(&idle, now));
        // A file from before `seen` was written counts its tabs.
        idle.state.tabs = 1;
        assert!(wanted_back(&idle, now));
        idle.state.tabs = 0;
        // One that worked comes back whoever saw it.
        idle.state.status = STATUS_BUSY.into();
        assert!(wanted_back(&idle, now));
        idle.found = Found::Alive;
        assert!(!wanted_back(&idle, now));
        let mut told = entry("claude-told", SESSION, STATUS_ENDED, Found::Recoverable);
        told.state.tabs = 0;
        told.state.seen = 0;
        told.state.last = STATUS_IDLE.into();
        assert!(!wanted_back(&told, now));
        told.state.last = STATUS_BUSY.into();
        assert!(wanted_back(&told, now));
    }

    #[test]
    fn claude_is_the_program_or_the_nearest_one_in_a_terminal_below_it() {
        // 100 is the program the keeper started; 1 is init.
        let parents = [
            (100, 90),
            (200, 100),
            (300, 200),
            (400, 300),
            (500, 400),
            (600, 1),
            (700, 90),
        ];
        let parent_of = |pid: i32| {
            parents
                .iter()
                .find(|(child, _)| *child == pid)
                .map(|(_, parent)| *parent)
        };
        // Its child, and what that started, three levels down at most.
        assert_eq!(levels_below(200, 100, parent_of), Some(1));
        assert_eq!(levels_below(300, 100, parent_of), Some(2));
        assert_eq!(levels_below(400, 100, parent_of), Some(3));
        assert_eq!(levels_below(500, 100, parent_of), None);
        // The program itself has its own file; other Claudes of the host,
        // a process that is gone, and one init took over are none of its.
        assert_eq!(levels_below(100, 100, parent_of), None);
        assert_eq!(levels_below(700, 100, parent_of), None);
        assert_eq!(levels_below(800, 100, parent_of), None);
        assert_eq!(levels_below(600, 100, parent_of), None);

        let claude = |levels: usize, pid: i32, started: u64, in_terminal: bool| {
            let registry = Registry {
                session: SESSION.into(),
                started,
                in_terminal,
                ..Registry::default()
            };
            (levels, pid, registry)
        };
        let chosen = |below: Vec<(usize, i32, Registry)>| {
            nearest(below.into_iter()).map(|(pid, _)| pid)
        };
        // The child that runs the session stays the keeper's Claude while
        // the session starts others below it: a `claude -p` and a
        // `claude` in a terminal from a tool call, both newer than it.
        assert_eq!(
            chosen(vec![
                claude(2, 300, 9, false),
                claude(1, 200, 5, true),
                claude(3, 400, 8, true),
            ]),
            Some(200)
        );
        // At one level, the one that started first.
        assert_eq!(chosen(vec![claude(2, 310, 7, true), claude(2, 300, 5, true)]), Some(300));
        // A `claude -p` alone isn't one to follow.
        assert_eq!(chosen(vec![claude(1, 200, 5, false)]), None);
        assert_eq!(chosen(Vec::new()), None);

        assert_eq!(parent_in_stat("300 (claude) S 200 300 300 34816 300"), Some(200));
        assert_eq!(parent_in_stat("300 (a (b) c) R 200 1 1"), Some(200));
        assert_eq!(parent_in_stat("300"), None);
    }

    #[test]
    fn the_registry_file_of_a_process_below_the_program_is_found() {
        let folder = test_folder("below");
        let register = |pid: i32, started: u64, entrypoint: &str| {
            let text = format!(
                r#"{{"sessionId":"{SESSION}","status":"idle","startedAt":{started},"kind":"interactive","entrypoint":"{entrypoint}"}}"#
            );
            fs::write(folder.join(format!("{pid}.json")), text).unwrap();
        };
        // This test is a child of the program that runs the tests, which
        // the keeper started at 1000.
        let this = std::process::id() as i32;
        let program = parent_of(this).unwrap();
        assert!(program > 1);
        assert_eq!(Registry::of_program(&folder, program, 1000), None);
        // Other Claudes of the host aren't the program's, and one that
        // answers a hook isn't the one that runs the session.
        register(1, 2000, "cli");
        fs::write(folder.join("notes.json"), "{}").unwrap();
        register(this, 2000, "sdk-cli");
        assert_eq!(Registry::of_program(&folder, program, 1000), None);
        register(this, 2000, "cli");
        let found = Registry::of_program(&folder, program, 1000).unwrap();
        assert_eq!((found.0, found.1.started), (this, 2000));
        // A file a Claude left before the boot, under a pid that is this
        // one's now, is passed over; one a few seconds older is the
        // clock's doing.
        assert_eq!(Registry::of_program(&folder, program, 2000 + OLDER_BY + 1), None);
        assert!(Registry::of_program(&folder, program, 2000 + OLDER_BY).is_some());
        // The program's own file comes first, unless it is such a one.
        register(program, 3000, "cli");
        assert_eq!(Registry::of_program(&folder, program, 1000).unwrap().0, program);
        assert_eq!(
            Registry::of_program(&folder, program, 3000 + OLDER_BY + 1),
            None
        );
        fs::remove_file(folder.join(format!("{this}.json"))).unwrap();
        register(program, 0, "cli");
        assert_eq!(Registry::of_program(&folder, program, 5000).unwrap().0, program);
        fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn idle_counts_from_the_registrys_time() {
        let week = Duration::from_secs(7 * 24 * 3600);
        let now = 1_764_000_000_000 + week.as_millis() as u64;
        let mut registry = Registry {
            session: SESSION.into(),
            status: STATUS_IDLE.into(),
            since: 1_764_000_000_000,
            ..Registry::default()
        };
        assert!(registry.idle_for(week, now));
        assert!(!registry.idle_for(week, now - 1));
        registry.status = STATUS_BUSY.into();
        assert!(!registry.idle_for(week, now));
        // A file that doesn't say since when.
        registry.status = STATUS_IDLE.into();
        registry.since = 0;
        assert!(!registry.idle_for(week, now));
    }

    #[test]
    fn the_keepers_arguments() {
        let program = ["resume".to_string(), SESSION.to_string()];
        let keep = Keep {
            name: "claude-name",
            folder: Path::new("/home/me/project"),
            size: Size {
                columns: 80,
                lines: 24,
                width: 800,
                height: 480,
            },
            scrollback: Some(5000),
            session: SESSION,
            launcher: Path::new("/home/me/launch.sh"),
            title: Some("claude"),
            expire: Some(60),
            seen: 1_764_000_500,
            config: None,
            program: &program,
        };
        let arguments: Vec<String> = keep
            .arguments()
            .into_iter()
            .map(|argument| argument.into_string().unwrap())
            .collect();
        assert_eq!(
            arguments.join(" "),
            format!(
                "claude-name /home/me/project 80 24 800 480 5000 --kind claude-plain \
                 --session {SESSION} --launcher /home/me/launch.sh --title claude --expire 60 \
                 --seen 1764000500 -- resume {SESSION}"
            )
        );
    }

    #[test]
    fn a_session_lock_holds_others_off_and_leaves_no_file() {
        let folder = test_folder("lock");
        let lock = SessionLock::take(&folder, SESSION).unwrap();
        let path = folder.join(format!("{SESSION}.lock"));
        assert!(path.exists());
        let waiter = std::thread::spawn({
            let folder = folder.clone();
            move || {
                let waited = Instant::now();
                let lock = SessionLock::take(&folder, SESSION).unwrap();
                (waited.elapsed(), lock)
            }
        });
        std::thread::sleep(Duration::from_millis(200));
        drop(lock);
        let (waited, second) = waiter.join().unwrap();
        assert!(waited >= Duration::from_millis(150), "waited {waited:?}");
        assert!(path.exists());
        drop(second);
        assert!(!path.exists());
        fs::remove_dir_all(folder).unwrap();
    }
}
