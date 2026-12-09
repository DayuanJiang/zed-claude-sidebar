//! `zed-term keep`: runs a terminal's shell on a PTY of its own and keeps a
//! copy of its screen in alacritty, the emulator Zed's tabs run, while tabs
//! come and go. One tab at a time, the owner, shows the terminal: it gets a
//! snapshot of the copy and then the shell's output as it comes, its size
//! is the PTY's, and its Zed answers the program's queries. Other tabs watch
//! until Enter takes the terminal over. A tab Zed hasn't drawn yet, as one
//! behind others after a restart, has a terminal of 0 by 0: it connects and
//! gets the screen as the others do, and its size counts once it has one.
//!
//! The keeper of a plain Claude (`claude-plain`, see `claude.rs`) says in a
//! state file which session its Claude shows, checks the session a tab or a
//! Stop names, starts Claude again when a signal ended it, and leaves the
//! state file when it is killed itself, as when the host goes down.

use crate::claude::{self, Registry, StateFile};
use crate::files::{Files, Record, valid_id};
use crate::protocol::{self, Hello, Message, Size, Stop, VERSION};
use crate::status::{self, Reply, Status};
use crate::{Kind, RESET_SCREEN, log, snapshot};
use alacritty_terminal::event::{Event, EventListener, WindowSize};
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::term::{Config, Term};
use alacritty_terminal::vte::ansi::Processor;
use anyhow::{Context as _, Result};
use parking_lot::{Condvar, Mutex};
use std::collections::VecDeque;
use std::fs::{self, File};
use std::io::{self, Read as _, Write as _};
use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{FileTypeExt as _, OpenOptionsExt as _};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt as _;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant, SystemTime};

/// Lines of scrollback without a setting, Zed's default for its terminals.
pub const SCROLLBACK: usize = 10_000;
/// Zed's most, which its task terminals keep.
const MOST_SCROLLBACK: usize = 100_000;
/// Raw output queued for an owner past its last snapshot before it counts
/// as behind: its queue goes, and a new snapshot follows once it caught up.
const BEHIND_LIMIT: usize = 8 << 20;
/// Answers queued for a program that doesn't read its input go past this.
const ANSWERS_LIMIT: usize = 1 << 20;
/// How long a snapshot waits for the program to finish a sequence.
const GROUND_WAIT: Duration = Duration::from_millis(200);
/// The shortest time between two snapshots for an owner that falls behind,
/// as each replaces the tab's scrollback.
const RESNAPSHOT_GAP: Duration = Duration::from_secs(2);
const FRAME: usize = 64 << 10;
/// How often a tab that watches gets the screen again while it changes.
const VIEW_GAP: Duration = Duration::from_millis(250);
/// A tab that watches gets the terminal this long after its owner's
/// connection went, as the same tab often connects again within a second.
const PASS_AFTER: Duration = Duration::from_secs(5);
/// The status file changes at most this often.
const STATUS_GAP: Duration = Duration::from_millis(250);
/// How often the keeper of a plain Claude reads Claude's registry file.
const REGISTRY_GAP: Duration = Duration::from_secs(1);
/// A state file that doesn't change is written again this often: its age
/// tells whether its keeper went down with the host days ago.
const STATE_FRESH: Duration = Duration::from_secs(600);
/// A Claude that a signal ends again this soon after it was started again
/// isn't started a third time.
const CRASHES_AGAIN: Duration = Duration::from_secs(60);
/// How long the state file of a Claude that was told to end stays, see
/// `Keeper::claude_ended`.
const ENDED_STAYS: Duration = Duration::from_secs(10);
/// A terminal's size until a tab that knows its own gives one, what
/// programs take for a terminal without a size.
const UNKNOWN_SIZE: Size = Size {
    columns: 80,
    lines: 24,
    width: 0,
    height: 0,
};

pub struct Options {
    pub id: String,
    pub folder: PathBuf,
    pub size: Size,
    pub scrollback: usize,
    pub kind: Kind,
    /// The title the copy starts with, until the program sets one.
    pub title: Option<String>,
    /// What runs in place of `$SHELL -l`, when not empty. For a plain
    /// Claude: what its launcher gets, the mode and its arguments.
    pub program: Vec<String>,
    /// For a plain Claude: the session it starts with, and its launcher.
    pub session: String,
    pub launcher: Option<PathBuf>,
    /// The program ends when no tab connected this long after its start.
    pub expire: Option<Duration>,
    /// For a plain Claude that starts again after a boot: when a tab last
    /// showed its session (Unix seconds).
    pub seen: u64,
}

pub fn run(options: Options) -> Result<()> {
    let files = Files::of(&options.id)?;
    let plain = Plain::of(&options)?;
    let lock = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&files.lock)
        .with_context(|| format!("opening {}", files.lock.display()))?;
    // What looks for the keeper of a plain Claude tries its lock for a
    // moment (`attach::keeper_runs`), as while this one starts under the
    // name of one that went down with the host.
    let tries = if plain.is_some() { 20 } else { 1 };
    let mut locked = false;
    for _ in 0..tries {
        // SAFETY: flock on a descriptor this process owns.
        locked = unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0;
        if locked {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    if !locked {
        anyhow::bail!("terminal {} has a keeper already", options.id);
    }
    // The lock says no keeper serves this socket, nor tells this status.
    remove_if_there(&files.socket)?;
    remove_if_there(&files.status)?;
    let listener = UnixListener::bind(&files.socket)
        .with_context(|| format!("listening on {}", files.socket.display()))?;
    // The shell's ssh agent is a link of its own, which a later owner's agent
    // replaces when the connection it came with has gone.
    let agent = std::env::var("SSH_AUTH_SOCK")
        .ok()
        .filter(|path| is_socket(Path::new(path)));
    if let Some(agent) = &agent {
        link(Path::new(agent), &files.agent)?;
    }
    // A tab that isn't drawn yet starts it, as after a restart of the host.
    let size = if options.size.is_known() {
        usable(options.size)
    } else {
        UNKNOWN_SIZE
    };
    let program = std::env::current_exe().context("finding this program")?;
    let started = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |since| since.as_secs());
    let mut command = options.program.clone();
    if let Some(plain) = &plain {
        // What looks for the session finds this keeper from here on, before
        // Claude starts: nothing starts a second Claude for it meanwhile.
        let state = plain.state_file(0, 0, &options.folder, &program, started);
        claude::write_whole(&files.state, &state.text())?;
        command = plain.command(&options.program);
    }
    let (master, slave) = open_pty(size)?;
    let pty_path = tty_path(&slave);
    let pty_settings = tty_settings(&slave);
    let shell = spawn_on(
        slave,
        &Start {
            id: &options.id,
            folder: &options.folder,
            // A plain Claude gets the link also without an agent: a tab that
            // connects later brings one, as after a boot.
            agent: (agent.is_some() || plain.is_some()).then_some(files.agent.as_path()),
            program: &command,
            keeper: plain.is_some().then_some(program.as_path()),
        },
    )?;
    let answers = Answers::default();
    answers.0.lock().size = window_size(size);
    let scrollback = options.scrollback.min(MOST_SCROLLBACK);
    let mut term = new_term(size, scrollback, answers.clone());
    let mut parser = Processor::new();
    if let Some(title) = &options.title {
        // A tab that connects gets it in its snapshot, as the sidebar tells
        // a new session's tab by its title.
        let title: String = title.chars().filter(|character| !character.is_control()).collect();
        parser.advance(&mut term, format!("\x1b]2;{title}\x07").as_bytes());
    }
    let (input, input_queue) = mpsc::channel::<Vec<u8>>();
    let (timed_work, timed_work_wakes) = UnixStream::pair().context("opening a socket pair")?;
    timed_work.set_nonblocking(true)?;
    timed_work_wakes.set_nonblocking(true)?;
    let agent_link = agent.is_some() || plain.is_some();
    let keeper = Arc::new(Keeper {
        files,
        _lock: lock,
        id: options.id.clone(),
        program,
        folder: options.folder.clone(),
        started,
        shell: AtomicI32::new(shell),
        master,
        pty_path,
        pty_settings,
        registry: claude::registry_folder(),
        program_started: AtomicU64::new(now_millis()),
        expire: options.expire,
        began: Instant::now(),
        input,
        input_queued: AtomicUsize::new(0),
        timed_work,
        kind: options.kind,
        state: Mutex::new(State {
            term,
            parser,
            answers,
            size,
            clients: Vec::new(),
            next_client: 0,
            owner: None,
            snapshot_wanted: None,
            unowned_since: Some(Instant::now()),
            scrollback,
            version: 1,
            // What the programs of a Claude or pi tab say goes by their own
            // reports.
            status: (options.kind == Kind::Terminal).then(Status::default),
            foreground: shell,
            status_written_at: None,
            claims: 0,
            pass_at: None,
            left_owner: None,
            plain,
            connected_once: false,
        }),
        wake: Condvar::new(),
        exited: AtomicBool::new(false),
        exit_code: AtomicI32::new(0),
        signaled: AtomicBool::new(false),
        ending: AtomicBool::new(false),
        agent_link,
    });
    {
        let mut state = keeper.state.lock();
        keeper.write_record(&state);
        keeper.write_state(&mut state);
    }
    log(format!(
        "keeps terminal {} with shell {shell} in {}",
        options.id,
        options.folder.display()
    ));

    let writer = keeper.clone();
    std::thread::spawn(move || writer.write_input(input_queue));
    let waiter = keeper.clone();
    std::thread::spawn(move || waiter.wait_for_shell());
    let server = keeper.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            match stream {
                Ok(stream) => {
                    let keeper = server.clone();
                    std::thread::spawn(move || keeper.serve(stream));
                }
                Err(error) => log(format!("accepting a connection: {error}")),
            }
        }
    });
    keeper.read_pty(timed_work_wakes)
}

struct Keeper {
    files: Files,
    /// Held while this process runs; `zed-term stop` tells by it whether the
    /// keeper still runs when its socket doesn't answer.
    _lock: File,
    id: String,
    program: PathBuf,
    folder: PathBuf,
    started: u64,
    /// The pid of the program, which changes when a plain Claude is started
    /// again.
    shell: AtomicI32,
    master: OwnedFd,
    /// The PTY's other end and its settings at the start, for a program
    /// that starts again on it.
    pty_path: Option<PathBuf>,
    pty_settings: Option<libc::termios>,
    /// The folder of Claude Code's registry files, `<config>/sessions`.
    registry: Option<PathBuf>,
    /// When the program was started, last (Unix milliseconds): a registry
    /// file of a Claude that started before is another one's.
    program_started: AtomicU64,
    expire: Option<Duration>,
    began: Instant,
    /// Input for the shell, and answers to its program's queries, written by
    /// a thread of their own: the program may not read for a while.
    input: mpsc::Sender<Vec<u8>>,
    input_queued: AtomicUsize,
    /// What a tab's thread writes to has `read_pty` do its timed work now,
    /// see `do_timed_work`.
    timed_work: UnixStream,
    state: Mutex<State>,
    /// Wakes the threads that write to tabs.
    wake: Condvar,
    exited: AtomicBool,
    exit_code: AtomicI32,
    /// A signal ended the program, where `exit_code` alone can't tell: a
    /// Claude that gets SIGTERM ends by itself with code 143.
    signaled: AtomicBool,
    /// Set once the keeper ends, by the shell's end or a Stop; under the
    /// lock of `state`, so that what a tab or a Stop is told still holds
    /// when it is done.
    ending: AtomicBool,
    /// The shell's `SSH_AUTH_SOCK` is `files.agent`.
    agent_link: bool,
    kind: Kind,
}

struct State {
    term: Term<Answers>,
    parser: Processor,
    answers: Answers,
    /// The PTY's size, and the copy's.
    size: Size,
    clients: Vec<Client>,
    next_client: u64,
    owner: Option<u64>,
    /// The owner waits for a snapshot since then.
    snapshot_wanted: Option<Instant>,
    unowned_since: Option<Instant>,
    scrollback: usize,
    /// Counts the changes of the screen, for the tabs that watch it.
    version: u64,
    /// For a terminal: what its programs say, and what runs in front of its
    /// shell (the shell's process group when nothing does).
    status: Option<Status>,
    foreground: i32,
    status_written_at: Option<Instant>,
    /// Counts the tabs' claims: each connection and each take.
    claims: u64,
    /// When a tab that watches gets the terminal its owner left.
    pass_at: Option<Instant>,
    /// The tab that showed the terminal last and went, and the one it passed
    /// to: that one gives it back when the tab comes again, unless it was
    /// typed in.
    left_owner: Option<(String, Option<u64>)>,
    plain: Option<Plain>,
    /// A tab connected since the start, which `Options::expire` waits for.
    connected_once: bool,
}

/// What the keeper of a plain Claude knows of it, see `claude.rs`.
struct Plain {
    launcher: PathBuf,
    mode: String,
    source: String,
    boot: String,
    /// The session Claude shows: its registry file's, and until it has one,
    /// the one it was started for.
    session: String,
    status: String,
    since: u64,
    /// When Claude's registry file was last read.
    read_at: Option<Instant>,
    /// The state file as last written, and when.
    written: Option<(String, Instant)>,
    /// When Claude was started again after a signal ended it.
    started_again: Option<Instant>,
    /// The status from before `ended`, see `StateFile::last`.
    last: String,
    /// The process that has Claude's registry file, once there is one: the
    /// program the keeper started or one below it, see
    /// `Registry::of_program`.
    claude: Option<i32>,
    /// When a tab was last connected, see `StateFile::seen`.
    seen: u64,
    /// The keeper's `CLAUDE_CONFIG_DIR`, see `StateFile::config`.
    config: String,
}

impl Plain {
    /// For a keeper of `claude-plain`: what its options say of the Claude
    /// it starts.
    fn of(options: &Options) -> Result<Option<Plain>> {
        if options.kind != Kind::ClaudePlain {
            return Ok(None);
        }
        anyhow::ensure!(
            valid_id(&options.session),
            "claude-plain takes --session <session id>"
        );
        let launcher = options
            .launcher
            .clone()
            .context("claude-plain takes --launcher <path>")?;
        let (mode, session, source, cut_off) = match options.program.as_slice() {
            [mode, session] if mode == "new" => ("new", session, "", false),
            [mode, session, source] if mode == "fork" => ("fork", session, source.as_str(), false),
            [mode, session, flags @ ..] if mode == "resume" => {
                let source = flags
                    .iter()
                    .position(|flag| flag == "--fork-of")
                    .and_then(|index| flags.get(index + 1))
                    .map_or("", String::as_str);
                let cut_off = flags.iter().any(|flag| flag == "--continue");
                ("resume", session, source, cut_off)
            }
            _ => anyhow::bail!(
                "claude-plain takes -- new <session id> | fork <session id> <source session id> \
                 | resume <session id> [--continue] [--saved-env] [--fork-of <source session id>]"
            ),
        };
        anyhow::ensure!(
            *session == options.session,
            "the launcher's session isn't the one of --session"
        );
        anyhow::ensure!(
            source.is_empty() || valid_id(source),
            "not a session's id: {source:?}"
        );
        Ok(Some(Plain {
            launcher,
            mode: mode.to_string(),
            source: source.to_string(),
            boot: claude::boot_id(),
            session: options.session.clone(),
            // A session that goes on with work that was cut off counts as
            // working from the start: the host may go down again before
            // Claude says so, as it does three times a night for patches.
            status: if cut_off {
                claude::STATUS_BUSY
            } else {
                claude::STATUS_STARTING
            }
            .to_string(),
            since: 0,
            read_at: None,
            written: None,
            started_again: None,
            last: String::new(),
            claude: None,
            seen: options.seen,
            config: std::env::var("CLAUDE_CONFIG_DIR").unwrap_or_default(),
        }))
    }

    /// The launcher with what it gets.
    fn command(&self, arguments: &[String]) -> Vec<String> {
        let mut command = vec![
            "sh".to_string(),
            self.launcher.to_string_lossy().into_owned(),
        ];
        command.extend(arguments.iter().cloned());
        command
    }

    /// What the launcher gets to start the session again after a signal
    /// ended Claude.
    fn again(&self) -> Vec<String> {
        let mut arguments = vec![
            "resume".to_string(),
            self.session.clone(),
            "--saved-env".to_string(),
        ];
        if self.status == claude::STATUS_BUSY {
            arguments.push("--continue".to_string());
        }
        if !self.source.is_empty() {
            arguments.extend(["--fork-of".to_string(), self.source.clone()]);
        }
        arguments
    }

    /// Takes what Claude's registry file says; without one, as before
    /// Claude wrote it, what is known stays.
    fn follow(&mut self, registry: Option<&Registry>) {
        self.read_at = Some(Instant::now());
        let Some(registry) = registry else {
            return;
        };
        if registry.session != self.session {
            // `/clear` gave Claude another session, which is no copy.
            self.source.clear();
            self.session = registry.session.clone();
        }
        self.status = registry.status.clone();
        self.since = registry.since;
    }

    fn state_file(
        &self,
        pid: i32,
        tabs: usize,
        folder: &Path,
        program: &Path,
        started: u64,
    ) -> StateFile {
        StateFile {
            session: self.session.clone(),
            status: self.status.clone(),
            since: self.since,
            tabs,
            pid,
            keeper: std::process::id() as i32,
            folder: folder.to_path_buf(),
            program: program.to_path_buf(),
            launcher: self.launcher.clone(),
            mode: self.mode.clone(),
            source: self.source.clone(),
            boot: self.boot.clone(),
            started,
            last: self.last.clone(),
            seen: self.seen,
            config: Some(self.config.clone()),
        }
    }
}

/// What a Stop's conditions are held against.
struct StopFacts<'a> {
    /// Claude shows the session the Stop names, or it names none.
    session_shown: bool,
    /// Claude says it is idle; for other programs, nothing runs in front
    /// of the shell.
    idle: bool,
    /// Something runs in front of the shell.
    command_runs: bool,
    /// The connected tabs: their ids and their Zed installations.
    tabs: Vec<(&'a str, &'a str)>,
}

/// Why the keeper doesn't carry out `stop`, as `zed-term stop` prints it.
fn stop_refusal(stop: &Stop, facts: &StopFacts) -> Option<&'static str> {
    if !facts.session_shown {
        return Some("moved");
    }
    if stop.idle && !facts.idle {
        return Some("busy");
    }
    if let Some(closing) = &stop.tabs
        && facts
            .tabs
            .iter()
            .any(|(tab, _)| !closing.iter().any(|closing| closing == tab))
    {
        return Some("shown");
    }
    if let Some(install) = &stop.only_for {
        if facts.command_runs {
            return Some("busy");
        }
        if facts.tabs.iter().any(|(_, theirs)| theirs != install) {
            return Some("shown");
        }
    }
    None
}

fn now_seconds() -> u64 {
    now_millis() / 1000
}

fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as u64)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Role {
    Watching,
    /// The owner, before its snapshot.
    Waiting,
    Live,
    /// The owner, whose output went for being too far behind.
    Behind,
}

struct Client {
    id: u64,
    hello: Hello,
    size: Size,
    role: Role,
    queue: VecDeque<Frame>,
    /// Raw output queued and not written yet.
    queued_output: usize,
    last_snapshot: Option<Instant>,
    /// Snapshot frames not written yet.
    snapshot_frames: usize,
    /// The owner resized while its snapshot was on the way, and gets another
    /// once it's there.
    snapshot_again: bool,
    /// To close the connection when its tab connects again.
    stream: Option<UnixStream>,
    /// For a tab that watches: the screen's `State::version` it last got,
    /// when, and the note under it.
    seen: u64,
    view_at: Option<Instant>,
    note: String,
    /// When it last connected or took the terminal, of `State::claims`.
    claimed: u64,
    /// Keys went to the terminal from it since it got the terminal.
    typed: bool,
}

struct Frame {
    bytes: Vec<u8>,
    /// The shell's output in it, which counts toward `BEHIND_LIMIT`.
    output: usize,
    /// The keeper's answers to the queries in this output: the owner's Zed
    /// answers them once it gets the frame, and the keeper when it doesn't.
    answers: Vec<u8>,
    snapshot: bool,
    last: bool,
    /// A message the tab must get although the frames before it go, as
    /// `Exit` and `Showing`.
    keep: bool,
    /// The screen for a tab that watches, which a newer one replaces before
    /// it goes.
    view: bool,
}

impl Frame {
    fn message(message: &Message) -> Frame {
        Frame {
            bytes: message.encode(),
            output: 0,
            answers: Vec::new(),
            snapshot: false,
            last: matches!(message, Message::Exit(_)),
            keep: matches!(message, Message::Exit(_) | Message::Showing),
            view: false,
        }
    }
}

impl Client {
    /// Drops the frames not being written yet, but for those to keep, and
    /// gives their answers.
    fn drop_queue(&mut self) -> Vec<u8> {
        let mut answers = Vec::new();
        let mut kept = VecDeque::new();
        for frame in self.queue.drain(..) {
            if frame.keep {
                kept.push_back(frame);
            } else {
                answers.extend(frame.answers);
            }
        }
        self.queue = kept;
        self.queued_output = 0;
        self.snapshot_frames = 0;
        self.snapshot_again = false;
        answers
    }

    fn owns(&self) -> bool {
        self.role != Role::Watching
    }

    /// Makes the tab watch, saying `note` (the usual one for `kind` when
    /// empty), and gets it the screen at once.
    fn watch(&mut self, note: String, kind: Kind) {
        self.role = Role::Watching;
        self.queue.push_back(Frame::message(&Message::Watching(note.clone())));
        self.note = if note.is_empty() {
            kind.watching_note().to_string()
        } else {
            note
        };
        self.seen = 0;
        self.view_at = None;
    }
}

impl State {
    fn client_mut(&mut self, id: u64) -> Option<&mut Client> {
        self.clients.iter_mut().find(|client| client.id == id)
    }

    fn owner_mut(&mut self) -> Option<&mut Client> {
        let owner = self.owner?;
        self.client_mut(owner)
    }
}

/// What alacritty would write back to the PTY: answers to queries.
#[derive(Clone, Default)]
struct Answers(Arc<Mutex<AnswerState>>);

struct AnswerState {
    bytes: Vec<u8>,
    size: WindowSize,
}

impl Default for AnswerState {
    fn default() -> Self {
        AnswerState {
            bytes: Vec::new(),
            size: window_size(Size::default()),
        }
    }
}

impl Answers {
    fn take(&self) -> Vec<u8> {
        std::mem::take(&mut self.0.lock().bytes)
    }
}

impl EventListener for Answers {
    fn send_event(&self, event: Event) {
        let mut state = self.0.lock();
        match event {
            Event::PtyWrite(text) => state.bytes.extend_from_slice(text.as_bytes()),
            Event::TextAreaSizeRequest(format) => {
                let text = format(state.size);
                state.bytes.extend_from_slice(text.as_bytes());
            }
            _ => {}
        }
    }
}

struct TermSize(Size);

impl Dimensions for TermSize {
    fn total_lines(&self) -> usize {
        self.screen_lines()
    }

    fn screen_lines(&self) -> usize {
        usize::from(self.0.lines)
    }

    fn columns(&self) -> usize {
        usize::from(self.0.columns)
    }
}

/// The copy of the terminal: the configuration of Zed's own terminals
/// (`pty_term_config`), with `scrollback` lines.
fn new_term(size: Size, scrollback: usize, answers: Answers) -> Term<Answers> {
    let config = Config {
        scrolling_history: scrollback,
        ..Config::default()
    };
    Term::new(config, &TermSize(size), answers)
}

/// A size alacritty takes: at least two columns and a line.
fn usable(size: Size) -> Size {
    Size {
        columns: size.columns.max(2),
        lines: size.lines.max(1),
        ..size
    }
}

fn window_size(size: Size) -> WindowSize {
    WindowSize {
        num_lines: size.lines,
        num_cols: size.columns,
        cell_width: size.width / size.columns.max(1),
        cell_height: size.height / size.lines.max(1),
    }
}

impl Keeper {
    fn shell(&self) -> i32 {
        self.shell.load(Ordering::SeqCst)
    }

    fn write_record(&self, state: &State) {
        if self.ending.load(Ordering::SeqCst) {
            return;
        }
        let record = Record {
            shell: self.shell(),
            folder: self.folder.clone(),
            started: self.started,
            keeper: std::process::id() as i32,
            program: self.program.clone(),
            tabs: state.clients.len(),
            socket: self.files.socket.clone(),
        };
        if let Err(error) = record.write(&self.files.record) {
            log(format!("{error:#}"));
        }
    }

    /// Reads what a plain Claude says of itself at this moment, and says
    /// it on in the state file. What a tab or a Stop is told goes by this
    /// read: a `/clear` may be newer than the one before.
    fn read_registry(&self, state: &mut State) -> Option<Registry> {
        let plain = state.plain.as_mut()?;
        let since = self.program_started.load(Ordering::SeqCst);
        let found = self
            .registry
            .as_ref()
            .and_then(|folder| Registry::of_program(folder, self.shell(), since));
        let (claude, registry) = found.unzip();
        plain.claude = claude;
        plain.follow(registry.as_ref());
        self.write_state(state);
        registry
    }

    /// Writes the state file of a plain Claude when it says something new,
    /// or wasn't written for a while.
    fn write_state(&self, state: &mut State) {
        if self.ending.load(Ordering::SeqCst) {
            return;
        }
        let tabs = state.clients.len();
        let Some(plain) = &mut state.plain else {
            return;
        };
        let claude = plain.claude.unwrap_or_else(|| self.shell());
        let text_of = |plain: &Plain| {
            plain
                .state_file(claude, tabs, &self.folder, &self.program, self.started)
                .text()
        };
        let mut text = text_of(plain);
        if plain
            .written
            .as_ref()
            .is_some_and(|(written, at)| *written == text && at.elapsed() < STATE_FRESH)
        {
            return;
        }
        if tabs > 0 {
            // Each write while a tab is connected says so: a tab of a Mac
            // that sleeps is gone by the time the host goes down.
            plain.seen = now_seconds();
            text = text_of(plain);
        }
        match claude::write_whole(&self.files.state, &text) {
            Ok(()) => plain.written = Some((text, Instant::now())),
            Err(error) => log(format!("{error:#}")),
        }
    }

    /// Begins to end the program on the keeper's own account, and says
    /// whether the keeper ended already. Before a signal goes to a plain
    /// Claude its state file says `stopping`, which nothing takes for a
    /// session the host cut off, and which holds a tab that opens the
    /// session off until this Claude is gone: the two would run under one
    /// session id. What starts it again goes at once.
    fn begin_stop(&self, state: &mut State) -> bool {
        if self.ending.load(Ordering::SeqCst) {
            return true;
        }
        if let Some(plain) = &mut state.plain {
            plain.status = claude::STATUS_STOPPING.to_string();
        }
        self.write_state(state);
        self.ending.store(true, Ordering::SeqCst);
        if self.kind == Kind::ClaudePlain
            && let Err(error) = remove_if_there(&self.files.environment)
        {
            log(format!("{error:#}"));
        }
        false
    }

    /// Takes away what says that this keeper runs a session, and what
    /// starts it again.
    fn remove_state(&self) {
        if self.kind != Kind::ClaudePlain {
            return;
        }
        for path in [&self.files.state, &self.files.environment] {
            if let Err(error) = remove_if_there(path) {
                log(format!("{error:#}"));
            }
        }
    }

    /// Follows what a plain Claude says of itself, every `REGISTRY_GAP`.
    fn follow_claude(&self, state: &mut State) {
        if state
            .plain
            .as_ref()
            .is_some_and(|plain| plain.read_at.is_none_or(|at| at.elapsed() >= REGISTRY_GAP))
        {
            self.read_registry(state);
        }
    }

    fn send_input(&self, bytes: Vec<u8>) {
        self.input_queued.fetch_add(bytes.len(), Ordering::Relaxed);
        if self.input.send(bytes).is_err() {
            log("the PTY's writer stopped");
        }
    }

    fn send_answers(&self, answers: Vec<u8>) {
        if answers.is_empty() {
            return;
        }
        if self.input_queued.load(Ordering::Relaxed) > ANSWERS_LIMIT {
            log("drops answers to queries: the program doesn't read its input");
            return;
        }
        self.send_input(answers);
    }

    /// Has `read_pty` do its timed work (`on_time`) now. It waits for the
    /// program's output for a time it worked out before the wait, half a
    /// second while nothing is due, and what a tab does meanwhile can make
    /// work due at once: the screen again for a tab that got its size, the
    /// view for a tab that watches. Until 2026-11-19 that work waited for
    /// the program's next output or the end of the wait: a tab that
    /// connected before Zed drew it showed the screen laid out for no size,
    /// the last 6 rows of Claude's at its top, for a median of 0.3 s and up
    /// to 0.6 s after it got its size (`keeper_tick.py`, 12 rounds with a
    /// program that prints nothing).
    fn do_timed_work(&self) {
        if let Err(error) = (&self.timed_work).write(&[0])
            // Enough wakes wait already.
            && error.kind() != io::ErrorKind::WouldBlock
        {
            log(format!("waking the timed work: {error}"));
        }
    }

    fn write_input(&self, queue: mpsc::Receiver<Vec<u8>>) {
        let mut master = match self.master.try_clone() {
            Ok(master) => File::from(master),
            Err(error) => {
                log(format!("can't write to the PTY: {error}"));
                return;
            }
        };
        let mut failed = false;
        for bytes in queue {
            if let Err(error) = master.write_all(&bytes)
                && !failed
            {
                // After the shell ended, until the keeper does.
                log(format!("writing to the PTY: {error}"));
                failed = true;
            }
            self.input_queued.fetch_sub(bytes.len(), Ordering::Relaxed);
        }
    }

    fn wait_for_shell(&self) {
        let shell = self.shell();
        loop {
            let mut status = 0;
            // SAFETY: waits for this process's own child.
            let result = unsafe { libc::waitpid(shell, &mut status, 0) };
            if result == shell {
                let code = if libc::WIFEXITED(status) {
                    libc::WEXITSTATUS(status)
                } else if libc::WIFSIGNALED(status) {
                    self.signaled.store(true, Ordering::SeqCst);
                    128 + libc::WTERMSIG(status)
                } else {
                    continue;
                };
                self.exit_code.store(code, Ordering::SeqCst);
                self.exited.store(true, Ordering::SeqCst);
                return;
            }
            if result < 0 && io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
                log(format!("waiting for the shell: {}", io::Error::last_os_error()));
                self.exited.store(true, Ordering::SeqCst);
                return;
            }
        }
    }

    /// Reads the shell's output into the copy and the owner's queue, and
    /// does what waits for a time, or for `wakes` (`do_timed_work`); ends
    /// the keeper once the shell ended.
    fn read_pty(self: &Arc<Self>, mut wakes: UnixStream) -> ! {
        let mut master = match self.master.try_clone() {
            Ok(master) => File::from(master),
            Err(error) => {
                log(format!("can't read the PTY: {error}"));
                std::process::exit(1);
            }
        };
        let mut buffer = vec![0; 1 << 16];
        let mut closed = false;
        let mut exited_at = None;
        let mut checked_unwatched = Instant::now();
        loop {
            let wait = self.wait_millis();
            let mut read = 0;
            let mut polled = [
                libc::pollfd {
                    // A negative descriptor is left out.
                    fd: if closed { -1 } else { self.master.as_raw_fd() },
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: wakes.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            // SAFETY: two pollfds for descriptors this process owns.
            let ready = unsafe { libc::poll(polled.as_mut_ptr(), 2, wait) };
            let [pty, woken] = polled;
            if ready > 0 && woken.revents != 0 {
                // All the wakes that wait are one.
                if let Err(error) = wakes.read(&mut buffer)
                    && error.kind() != io::ErrorKind::WouldBlock
                {
                    log(format!("reading the wakes of the timed work: {error}"));
                }
            }
            if ready > 0 && pty.revents != 0 {
                match master.read(&mut buffer) {
                    Ok(0) => closed = true,
                    Ok(count) => {
                        read = count;
                        self.output(&buffer[..count]);
                    }
                    Err(error)
                        if matches!(
                            error.kind(),
                            io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
                        ) => {}
                    // EIO once no process has the PTY open any more.
                    Err(_) => closed = true,
                }
            }
            if let Err(panic) = catch_unwind(AssertUnwindSafe(|| self.on_time())) {
                log(format!("timed work failed: {}", panic_text(&panic)));
            }
            self.stop_if_expired();
            if self.exited.load(Ordering::SeqCst) {
                let since = *exited_at.get_or_insert_with(Instant::now);
                // What the shell wrote last goes out first; programs it left
                // in the background that still write don't hold the end.
                if closed || read == 0 || since.elapsed() > Duration::from_secs(1) {
                    if self.kind != Kind::ClaudePlain {
                        self.finish();
                    }
                    // Gives back when Claude runs again, on the same PTY.
                    self.claude_ended();
                    closed = false;
                    exited_at = None;
                }
            }
            if checked_unwatched.elapsed() > Duration::from_secs(60) {
                checked_unwatched = Instant::now();
                self.stop_if_unwatched();
            }
        }
    }

    fn wait_millis(&self) -> i32 {
        let state = self.state.lock();
        let busy = state.snapshot_wanted.is_some()
            || state.clients.iter().any(|client| {
                client.role == Role::Behind || client.snapshot_again
            });
        let watched = state
            .clients
            .iter()
            .any(|client| client.role == Role::Watching && client.seen != state.version);
        let wait = if busy {
            20
        } else if watched {
            VIEW_GAP.as_millis() as i32 / 2
        } else {
            500
        };
        // A plain Claude's registry file is read when it is due.
        match state.plain.as_ref().and_then(|plain| plain.read_at) {
            Some(read_at) => {
                let due = REGISTRY_GAP.saturating_sub(read_at.elapsed());
                wait.min(due.as_millis() as i32 + 1)
            }
            None => wait,
        }
    }

    fn output(&self, bytes: &[u8]) {
        self.feed(&mut self.state.lock(), bytes);
    }

    /// Takes `bytes` as the program's output: into the copy, and to the
    /// tab that shows the terminal.
    fn feed(&self, state: &mut State, bytes: &[u8]) {
        let fed = catch_unwind(AssertUnwindSafe(|| {
            state.parser.advance(&mut state.term, bytes);
            // Synchronized updates only time when a screen shows what came,
            // and nobody looks at this copy: everything takes effect at once,
            // and each frame carries the answers to its own queries.
            state.parser.stop_sync(&mut state.term);
        }));
        if let Err(panic) = fed {
            log(format!(
                "the terminal copy failed, it starts over: {}",
                panic_text(&panic)
            ));
            state.term = new_term(state.size, state.scrollback, state.answers.clone());
            state.parser = Processor::new();
        }
        state.version += 1;
        if let Some(status) = &mut state.status
            && status.feed(bytes) == Reply::Query
        {
            // Zed's terminal doesn't answer it; the keeper keeps the record.
            self.send_answers(status::QUERY_REPLY.to_vec());
        }
        let answers = state.answers.take();
        match state.owner_mut().filter(|owner| owner.role == Role::Live) {
            Some(owner) => {
                owner.queue.push_back(Frame {
                    bytes: Message::Output(bytes.to_vec()).encode(),
                    output: bytes.len(),
                    answers,
                    snapshot: false,
                    last: false,
                    keep: false,
                    view: false,
                });
                owner.queued_output += bytes.len();
                if owner.queued_output > BEHIND_LIMIT {
                    log("the owner fell behind; its output waits for a snapshot");
                    let dropped = owner.drop_queue();
                    owner.role = Role::Behind;
                    self.send_answers(dropped);
                }
                self.wake.notify_all();
            }
            None => self.send_answers(answers),
        }
        if state.snapshot_wanted.is_some() {
            self.try_snapshot(state, false);
        }
    }

    fn on_time(&self) {
        self.follow_foreground();
        let mut state = self.state.lock();
        let state = &mut *state;
        self.write_status(state);
        self.follow_claude(state);
        self.pass_to_watcher(state);
        self.send_views(state);
        if let Some(wanted) = state.snapshot_wanted {
            self.try_snapshot(state, wanted.elapsed() >= GROUND_WAIT);
        }
        if let Some(owner) = state.owner_mut()
            && owner.queue.is_empty()
            && (owner.snapshot_again
                || (owner.role == Role::Behind
                    && owner
                        .last_snapshot
                        .is_none_or(|last| last.elapsed() >= RESNAPSHOT_GAP)))
        {
            owner.role = Role::Waiting;
            owner.snapshot_again = false;
            state.snapshot_wanted = Some(Instant::now());
            self.try_snapshot(state, false);
        }
    }

    /// Gives the terminal its owner left to the tab that watches and claimed
    /// it last, `PASS_AFTER` after the owner went.
    fn pass_to_watcher(&self, state: &mut State) {
        if state
            .pass_at
            .is_none_or(|at| Instant::now() < at)
            || self.ending.load(Ordering::SeqCst)
        {
            return;
        }
        state.pass_at = None;
        if state.owner.is_some() {
            return;
        }
        let Some((id, tab)) = state
            .clients
            .iter()
            .filter(|client| client.role == Role::Watching)
            // A drawn tab before one Zed hasn't drawn yet.
            .max_by_key(|client| (client.size.is_known(), client.claimed))
            .map(|client| (client.id, client.hello.tab.clone()))
        else {
            return;
        };
        log(format!("passes it to tab {tab}, as the tab that showed it went"));
        if let Some((_, passed_to)) = &mut state.left_owner {
            *passed_to = Some(id);
        }
        self.make_owner(state, id);
    }

    /// Tells the terminal's status what runs in front of its shell now.
    fn follow_foreground(&self) {
        let foreground = self.foreground();
        {
            let state = self.state.lock();
            if state.status.is_none() || state.foreground == foreground || foreground <= 0 {
                return;
            }
        }
        // `ps` is the same on Linux and macOS; it runs when the command in
        // front changes, outside the lock.
        let command = (foreground != self.shell()).then(|| command_line(foreground));
        let mut state = self.state.lock();
        state.foreground = foreground;
        if let Some(status) = &mut state.status {
            status.foreground(command, Instant::now());
        }
    }

    fn write_status(&self, state: &mut State) {
        let Some(status) = &mut state.status else {
            return;
        };
        if !status.changed()
            || state
                .status_written_at
                .is_some_and(|at| at.elapsed() < STATUS_GAP)
        {
            return;
        }
        let Some(summary) = status.take_change() else {
            return;
        };
        state.status_written_at = Some(Instant::now());
        let written = match summary {
            Some(summary) => {
                let temporary = self.files.status.with_extension("tmp");
                fs::write(&temporary, summary.text())
                    .and_then(|()| fs::rename(&temporary, &self.files.status))
                    .with_context(|| format!("writing {}", self.files.status.display()))
            }
            None => remove_if_there(&self.files.status),
        };
        if let Err(error) = written {
            log(format!("{error:#}"));
        }
    }

    /// Gives the tabs that watch the screen as it is now, when it changed
    /// since they got it, at most every `VIEW_GAP`.
    fn send_views(&self, state: &mut State) {
        if self.ending.load(Ordering::SeqCst) {
            return;
        }
        let version = state.version;
        let term = &state.term;
        let mut sent = false;
        for client in &mut state.clients {
            // A tab that isn't drawn gets its view once it has a size.
            if client.role != Role::Watching
                || !client.size.is_known()
                || client.seen == version
                || client.view_at.is_some_and(|at| at.elapsed() < VIEW_GAP)
            {
                continue;
            }
            let size = client.size;
            let note = &client.note;
            let Ok(view) = catch_unwind(AssertUnwindSafe(|| {
                snapshot::view(term, usize::from(size.columns), usize::from(size.lines), note)
            })) else {
                continue;
            };
            let frame = Frame {
                bytes: Message::Output(view).encode(),
                output: 0,
                answers: Vec::new(),
                snapshot: false,
                last: false,
                keep: false,
                view: true,
            };
            match client.queue.back_mut().filter(|last| last.view) {
                Some(last) => *last = frame,
                None => client.queue.push_back(frame),
            }
            client.seen = version;
            client.view_at = Some(Instant::now());
            sent = true;
        }
        if sent {
            self.wake.notify_all();
        }
    }

    /// Gives the owner a snapshot, once the parser is between sequences; with
    /// `force` it drops a sequence the program left unfinished.
    fn try_snapshot(&self, state: &mut State, force: bool) {
        if state.owner.is_none() {
            state.snapshot_wanted = None;
            return;
        }
        if !state.parser.is_ground() {
            if !force {
                return;
            }
            log("drops a sequence the program left unfinished for a snapshot");
            state.parser.cancel();
        }
        state.snapshot_wanted = None;
        let encoded = catch_unwind(AssertUnwindSafe(|| {
            snapshot::encode(&state.term, state.parser.preceding_char())
        }));
        let log_path = self.files.log.display().to_string();
        let Some(owner) = state.owner_mut() else {
            return;
        };
        let dropped = owner.drop_queue();
        let failed = encoded.is_err();
        match encoded {
            Ok(bytes) => {
                for chunk in bytes.chunks(FRAME) {
                    owner.queue.push_back(Frame {
                        bytes: Message::Output(chunk.to_vec()).encode(),
                        output: 0,
                        answers: Vec::new(),
                        snapshot: true,
                        last: false,
                        keep: false,
                        view: false,
                    });
                    owner.snapshot_frames += 1;
                }
                owner.role = Role::Live;
                owner.queued_output = 0;
                owner.last_snapshot = Some(Instant::now());
            }
            Err(panic) => {
                log(format!(
                    "couldn't copy the screen for a tab: {}",
                    panic_text(&panic)
                ));
                owner.watch(
                    format!(
                        "zed-term couldn't copy this screen; its log is {log_path}. Press Enter to try again."
                    ),
                    self.kind,
                );
            }
        }
        if failed {
            state.owner = None;
            state.unowned_since = Some(Instant::now());
        }
        self.send_answers(dropped);
        self.wake.notify_all();
    }

    fn make_owner(&self, state: &mut State, id: u64) {
        if let Some(old) = state.owner.filter(|old| *old != id)
            && let Some(client) = state.client_mut(old)
        {
            let dropped = client.drop_queue();
            client.watch(String::new(), self.kind);
            self.send_answers(dropped);
        }
        state.owner = Some(id);
        state.unowned_since = None;
        state.pass_at = None;
        state.claims += 1;
        let claims = state.claims;
        let Some(client) = state.client_mut(id) else {
            return;
        };
        client.claimed = claims;
        client.typed = false;
        log(format!("tab {} shows it", client.hello.tab));
        if client.role == Role::Watching {
            client.queue.push_back(Frame::message(&Message::Showing));
        }
        client.role = Role::Waiting;
        let size = client.size;
        let agent = client.hello.agent.clone();
        // A tab that isn't drawn yet leaves the size as it is.
        if size.is_known() {
            self.resize(state, size);
        }
        if self.agent_link && is_socket(Path::new(&agent)) {
            if let Err(error) = link(Path::new(&agent), &self.files.agent) {
                log(format!("{error:#}"));
            }
        }
        state.snapshot_wanted = Some(Instant::now());
        self.try_snapshot(state, false);
        self.wake.notify_all();
    }

    fn resize(&self, state: &mut State, size: Size) {
        let size = usable(size);
        if size == state.size {
            return;
        }
        state.size = size;
        if let Err(panic) = catch_unwind(AssertUnwindSafe(|| state.term.resize(TermSize(size)))) {
            log(format!(
                "resizing the terminal copy failed, it starts over: {}",
                panic_text(&panic)
            ));
            state.term = new_term(size, state.scrollback, state.answers.clone());
            state.parser = Processor::new();
        }
        state.answers.0.lock().size = window_size(size);
        state.version += 1;
        let window = libc::winsize {
            ws_row: size.lines,
            ws_col: size.columns,
            ws_xpixel: size.width,
            ws_ypixel: size.height,
        };
        // SAFETY: sets the size of the PTY this process owns.
        if unsafe { libc::ioctl(self.master.as_raw_fd(), libc::TIOCSWINSZ as _, &window) } != 0 {
            log(format!("resizing the PTY: {}", io::Error::last_os_error()));
        }
    }

    fn serve(self: Arc<Self>, stream: UnixStream) {
        let mut reader = match stream.try_clone() {
            Ok(reader) => reader,
            Err(error) => {
                log(format!("a connection: {error}"));
                return;
            }
        };
        match protocol::read(&mut reader) {
            Ok(Some(Message::Hello(hello))) => self.serve_tab(stream, reader, hello),
            Ok(Some(Message::Stop(stop))) => self.serve_stop(stream, stop),
            Ok(_) => {}
            Err(error) => log(format!("a connection: {error}")),
        }
    }

    fn serve_tab(self: Arc<Self>, mut stream: UnixStream, mut reader: UnixStream, hello: Hello) {
        if hello.version != VERSION {
            let refusal = Message::Refused(format!(
                "This terminal's keeper speaks version {VERSION} and the tab {}; open a new terminal.",
                hello.version
            ));
            if let Err(error) = protocol::write(&mut stream, &refusal) {
                log(format!("refusing a tab: {error}"));
            }
            return;
        }
        let id = {
            let mut state = self.state.lock();
            if let Some(answer) = self.turn_away(&mut state, &hello) {
                drop(state);
                if let Err(error) = protocol::write(&mut stream, &answer) {
                    log(format!("ending a tab's connection: {error}"));
                }
                return;
            }
            let state = &mut *state;
            state.connected_once = true;
            if let Some(plain) = &mut state.plain {
                plain.seen = now_seconds();
            }
            let id = state.next_client;
            state.next_client += 1;
            // The tab connected again while the host still holds its old
            // connection, which would count as a tab of its own until the
            // host noticed it's gone (a minute and more).
            if !hello.tab.is_empty() {
                let mut index = 0;
                while index < state.clients.len() {
                    if state.clients[index].hello.tab != hello.tab {
                        index += 1;
                        continue;
                    }
                    let mut old = state.clients.remove(index);
                    if let Some(old_stream) = old.stream.take()
                        && let Err(error) = old_stream.shutdown(std::net::Shutdown::Both)
                    {
                        log(format!("closing a tab's old connection: {error}"));
                    }
                    self.send_answers(old.drop_queue());
                    if state.owner == Some(old.id) {
                        state.owner = None;
                        state.snapshot_wanted = None;
                    }
                }
                self.wake.notify_all();
            }
            // The tab that left comes again: what it passed to gives it
            // back unless someone typed there.
            let returning = match &state.left_owner {
                Some((tab, passed_to)) if !hello.tab.is_empty() && *tab == hello.tab => {
                    Some(*passed_to)
                }
                _ => None,
            };
            if returning.is_some() || hello.take {
                state.left_owner = None;
            }
            let takes = hello.take
                || match state.owner.and_then(|owner| {
                    state.clients.iter().find(|client| client.id == owner)
                }) {
                    None => true,
                    Some(owner) if returning == Some(Some(owner.id)) && !owner.typed => {
                        log(format!("tab {} gets it back", hello.tab));
                        true
                    }
                    // An owner Zed hasn't drawn yet gives way to a tab that
                    // is drawn, as after a restart.
                    Some(owner) if !owner.size.is_known() && hello.size.is_known() => true,
                    // A tab connects again while the host still holds its
                    // old connection, or that of a Zed that quit since.
                    Some(owner) => {
                        let same = |mine: &str, theirs: &str| !mine.is_empty() && mine == theirs;
                        same(&hello.tab, &owner.hello.tab)
                            || (same(&hello.install, &owner.hello.install)
                                && !same(&hello.process, &owner.hello.process))
                    }
                };
            state.claims += 1;
            let claimed = state.claims;
            state.clients.push(Client {
                id,
                size: hello.size,
                hello,
                role: Role::Watching,
                queue: VecDeque::new(),
                queued_output: 0,
                last_snapshot: None,
                snapshot_frames: 0,
                snapshot_again: false,
                stream: stream.try_clone().ok(),
                seen: 0,
                view_at: None,
                note: String::new(),
                claimed,
                typed: false,
            });
            if takes {
                self.make_owner(state, id);
            } else if let Some(client) = state.client_mut(id) {
                client.watch(String::new(), self.kind);
            }
            self.write_record(state);
            self.write_state(state);
            self.do_timed_work();
            id
        };
        let writer = self.clone();
        std::thread::spawn(move || writer.write_frames(stream, id));
        if let Err(panic) = catch_unwind(AssertUnwindSafe(|| self.read_tab(id, &mut reader))) {
            log(format!("a tab's connection failed: {}", panic_text(&panic)));
        }
        let mut state = self.state.lock();
        let state = &mut *state;
        let mut tab = String::new();
        if let Some(index) = state.clients.iter().position(|client| client.id == id) {
            let mut client = state.clients.remove(index);
            self.send_answers(client.drop_queue());
            tab = std::mem::take(&mut client.hello.tab);
        }
        if state.owner == Some(id) {
            state.owner = None;
            state.snapshot_wanted = None;
            state.unowned_since = Some(Instant::now());
            if !tab.is_empty() {
                state.left_owner = Some((tab, None));
            }
            if !state.clients.is_empty() {
                state.pass_at = Some(Instant::now() + PASS_AFTER);
            }
        }
        if let Some(plain) = &mut state.plain {
            plain.seen = now_seconds();
        }
        self.write_record(state);
        self.write_state(state);
        self.wake.notify_all();
    }

    /// What a tab gets in place of the terminal: `Exit` from a keeper that
    /// ends, and `Moved` from one whose Claude shows another session than
    /// the tab's by now. A tab that looks for a session gets `Moved` from a
    /// keeper that ends too: it looks on, and starts the session again
    /// when its user asked for it.
    fn turn_away(&self, state: &mut State, hello: &Hello) -> Option<Message> {
        let named = !hello.session.is_empty();
        if self.ending.load(Ordering::SeqCst) {
            return Some(if named && state.plain.is_some() {
                Message::Moved
            } else {
                Message::Exit(self.exit_code.load(Ordering::SeqCst))
            });
        }
        if named && state.plain.is_some() {
            self.read_registry(state);
            if state
                .plain
                .as_ref()
                .is_some_and(|plain| plain.session != hello.session)
            {
                return Some(Message::Moved);
            }
        }
        None
    }

    /// Takes what tab `id` sends until it goes.
    fn read_tab(&self, id: u64, reader: &mut UnixStream) {
        loop {
            match protocol::read(reader) {
                Ok(Some(Message::Input(bytes))) => {
                    let owns = {
                        let mut state = self.state.lock();
                        let keys = status::is_key_input(&bytes);
                        let owns = match state.client_mut(id) {
                            Some(client) if client.owns() => {
                                client.typed |= keys;
                                true
                            }
                            _ => false,
                        };
                        if owns
                            && keys
                            && let Some(status) = &mut state.status
                        {
                            status.input(Instant::now());
                        }
                        owns
                    };
                    if owns {
                        self.send_input(bytes);
                    }
                }
                Ok(Some(Message::Resize(size))) => {
                    let mut state = self.state.lock();
                    let state = &mut *state;
                    let is_owner = state.owner == Some(id);
                    let undrawn_owner = state
                        .owner
                        .and_then(|owner| state.clients.iter().find(|client| client.id == owner))
                        .is_some_and(|owner| !owner.size.is_known());
                    let current = state.size;
                    let Some(client) = state.client_mut(id) else {
                        break;
                    };
                    let old = client.size;
                    client.size = size;
                    // A tab that watches gets the screen again at its size.
                    client.seen = 0;
                    if !size.is_known() {
                        continue;
                    }
                    if is_owner {
                        // A tab whose terminal had another size than this
                        // one, as one that wasn't drawn, got the screen laid
                        // out for another: it gets it again.
                        if client.snapshot_frames > 0 || usable(old) != current {
                            client.snapshot_again = true;
                        }
                        self.resize(state, size);
                    } else if undrawn_owner {
                        log(format!(
                            "tab {} is drawn and shows it, as the tab that shows it isn't",
                            client.hello.tab
                        ));
                        self.make_owner(state, id);
                    }
                    self.do_timed_work();
                }
                Ok(Some(Message::TakeOver)) => {
                    let mut state = self.state.lock();
                    // Taken on purpose: nothing goes back to the tab that left.
                    state.left_owner = None;
                    self.make_owner(&mut state, id);
                    self.do_timed_work();
                }
                Ok(Some(_)) => {}
                Ok(None) => break,
                Err(error) => {
                    log(format!("a tab's connection: {error}"));
                    break;
                }
            }
        }
    }

    fn write_frames(&self, mut stream: UnixStream, id: u64) {
        loop {
            let frame = {
                let mut state = self.state.lock();
                loop {
                    let Some(client) = state.client_mut(id) else {
                        return;
                    };
                    if let Some(frame) = client.queue.pop_front() {
                        break frame;
                    }
                    self.wake.wait(&mut state);
                }
            };
            if stream.write_all(&frame.bytes).is_err() {
                if let Err(error) = stream.shutdown(std::net::Shutdown::Both) {
                    log(format!("closing a tab's connection: {error}"));
                }
                return;
            }
            if (frame.snapshot || frame.output > 0)
                && let Some(client) = self.state.lock().client_mut(id)
            {
                if frame.snapshot {
                    client.snapshot_frames = client.snapshot_frames.saturating_sub(1);
                }
                client.queued_output = client.queued_output.saturating_sub(frame.output);
            }
            if frame.last {
                if let Err(error) = stream.shutdown(std::net::Shutdown::Write) {
                    log(format!("closing a tab's connection: {error}"));
                }
                return;
            }
        }
    }

    /// Carries out a Stop when what it asks for holds. That is decided, and
    /// the stop begun, under the lock a tab connects under: a tab that
    /// connects first counts, and one that comes later finds a keeper that
    /// ends.
    fn serve_stop(&self, mut stream: UnixStream, stop: Stop) {
        let mut session = None;
        let answer = {
            let mut state = self.state.lock();
            let state = &mut *state;
            let command_runs = self.foreground() != self.shell();
            // No registry file counts as busy: Claude starts.
            let registry = self.read_registry(state);
            let (session_shown, idle) = match &state.plain {
                Some(plain) => (
                    stop.session.is_empty() || plain.session == stop.session,
                    registry.is_some_and(|registry| registry.status == claude::STATUS_IDLE),
                ),
                None => (true, !command_runs),
            };
            let facts = StopFacts {
                session_shown,
                idle,
                command_runs,
                tabs: state
                    .clients
                    .iter()
                    .map(|client| (client.hello.tab.as_str(), client.hello.install.as_str()))
                    .collect(),
            };
            let refusal = stop_refusal(&stop, &facts);
            match refusal {
                Some(reason) => Some(Message::NotStopped(reason.into())),
                None => {
                    session = state.plain.as_ref().map(|plain| plain.session.clone());
                    let ending = self.begin_stop(state);
                    if ending {
                        // A keeper whose Claude was told to end: the file
                        // it left for a boot goes with the Stop.
                        self.remove_state();
                    }
                    ending.then_some(Message::Stopped)
                }
            }
        };
        if let Some(answer) = answer {
            if let Err(error) = protocol::write(&mut stream, &answer) {
                log(format!("answering a Stop: {error}"));
            }
            return;
        }
        log("stops the terminal");
        self.stop_processes();
        self.remove_state();
        // A keeper of the session that ended earlier in this boot may have
        // left its file: after a boot it would bring the session back.
        if let Some(session) = session
            && let Err(error) = claude::forget_dead_keepers_of(&session, &self.id)
        {
            log(format!("{error:#}"));
        }
        // What reads the record next finds it gone.
        for path in [&self.files.record, &self.files.socket] {
            if let Err(error) = remove_if_there(path) {
                log(format!("{error:#}"));
            }
        }
        if let Err(error) = protocol::write(&mut stream, &Message::Stopped) {
            log(format!("answering a Stop: {error}"));
        }
        self.end(Duration::from_secs(1));
    }

    /// Ends the shell and what runs in front of it: a hangup, and two seconds
    /// later a kill for what's left. The shell may end first; this goes on.
    fn stop_processes(&self) {
        let shell = self.shell();
        let mut groups = vec![shell];
        let front = self.foreground();
        if front > 0 && front != shell {
            groups.push(front);
        }
        let alive = |group: i32| {
            // SAFETY: signal 0 only checks whether the group exists.
            unsafe { libc::kill(-group, 0) == 0 }
        };
        for group in &groups {
            // SAFETY: signals a process group of this terminal.
            unsafe { libc::kill(-group, libc::SIGHUP) };
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && groups.iter().any(|group| alive(*group)) {
            std::thread::sleep(Duration::from_millis(50));
        }
        for group in &groups {
            if alive(*group) {
                // SAFETY: as above.
                unsafe { libc::kill(-group, libc::SIGKILL) };
            }
        }
    }

    fn foreground(&self) -> i32 {
        // SAFETY: reads the PTY's foreground process group.
        unsafe { libc::tcgetpgrp(self.master.as_raw_fd()) }
    }

    /// Ends a terminal no tab showed for a week (`ZED_CLAUDE_KEEP_UNWATCHED`
    /// seconds) while nothing runs in front of its shell, as a Mac that never
    /// comes back would keep it forever. A plain Claude may work for days
    /// with nobody looking: it ends once it also was idle for that long.
    fn stop_if_unwatched(&self) {
        // pi may work on while nobody looks, which ending it would lose.
        if self.kind == Kind::Pi {
            return;
        }
        let limit = std::env::var("ZED_CLAUDE_KEEP_UNWATCHED")
            .ok()
            .and_then(|seconds| seconds.parse().ok())
            .map_or(Duration::from_secs(7 * 24 * 3600), Duration::from_secs);
        {
            let mut state = self.state.lock();
            let state = &mut *state;
            let unwatched = state.clients.is_empty()
                && state.unowned_since.is_some_and(|since| since.elapsed() >= limit);
            if !unwatched {
                return;
            }
            let idle = if state.plain.is_some() {
                self.read_registry(state)
                    .is_some_and(|registry| registry.idle_for(limit, now_millis()))
            } else {
                self.foreground() == self.shell()
            };
            if !idle || self.begin_stop(state) {
                return;
            }
        }
        log("stops the terminal no tab showed for a week");
        self.stop_processes();
        self.remove_state();
        self.end(Duration::from_secs(1));
    }

    /// Ends a program no tab connected to within `expire` of its start, as
    /// a session started ahead of a click that never came. A tab that
    /// connects first keeps it for good: both are decided under one lock.
    fn stop_if_expired(&self) {
        let Some(expire) = self.expire else {
            return;
        };
        {
            let mut state = self.state.lock();
            if state.connected_once
                || self.began.elapsed() < expire
                || self.begin_stop(&mut state)
            {
                return;
            }
        }
        log("stops the program no tab connected to in time");
        self.stop_processes();
        self.remove_state();
        self.end(Duration::from_secs(1));
    }

    /// After a plain Claude ended and its last output went out. Gives back
    /// when Claude was started again; otherwise the keeper ends here.
    ///
    /// The state file goes when Claude ended by itself (`/exit`, code 0).
    /// After an error it stays and says `ended`, which nothing starts again,
    /// until it is old enough for what reads it to take it away. Claude
    /// that was told to end (it turns SIGTERM and SIGHUP into the codes 143
    /// and 129) may have been told by the host going down, which takes this
    /// keeper down within moments too: the file says `ended` at once, with
    /// the status from before, and goes only once the keeper still runs
    /// `ENDED_STAYS` later. Left by a keeper that went down, it starts the
    /// session again after the boot.
    fn claude_ended(self: &Arc<Self>) {
        let code = self.exit_code.load(Ordering::SeqCst);
        let mut state = self.state.lock();
        if self.ending.load(Ordering::SeqCst) {
            // A Stop ends the keeper.
            drop(state);
            loop {
                std::thread::park();
            }
        }
        // What a Claude that was killed said last is still there.
        self.read_registry(&mut state);
        // Claude that runs as a child of the program (see
        // `Registry::of_program`) and is killed has the program end with
        // the code a shell gives for the signal, 137 for SIGKILL. The codes
        // Claude ends with when it is told to, and on Ctrl+C, are no crash.
        let crashed = self.signaled.load(Ordering::SeqCst)
            || (code > 128 && !matches!(code, 129 | 130 | 143));
        if crashed {
            let again = state
                .plain
                .as_ref()
                .and_then(|plain| plain.started_again)
                .is_some_and(|at| at.elapsed() < CRASHES_AGAIN);
            if again {
                log(format!("signal {} ended Claude again", code - 128));
            } else {
                log(format!("signal {} ended Claude; starts it again", code - 128));
                match self.start_again(&mut state) {
                    Ok(()) => return,
                    Err(error) => log(format!("starting Claude again: {error:#}")),
                }
            }
            self.ending.store(true, Ordering::SeqCst);
            self.remove_state();
            drop(state);
            self.end(Duration::from_secs(2));
        }
        log(format!(
            "Claude ended with {code}, {} s after the keeper started",
            self.began.elapsed().as_secs()
        ));
        match code {
            0 => {
                self.ending.store(true, Ordering::SeqCst);
                self.remove_state();
            }
            143 | 129 => {
                self.write_ended(&mut state, true);
                drop(state);
                let ended = Instant::now();
                self.tell_exit(Duration::from_secs(2));
                std::thread::sleep(ENDED_STAYS.saturating_sub(ended.elapsed()));
                self.remove_state();
                self.leave();
            }
            _ => self.write_ended(&mut state, false),
        }
        drop(state);
        self.end(Duration::from_secs(2))
    }

    /// Says in the state file that Claude ended, as the last thing the
    /// keeper writes there; for one that was `told` to end, with the status
    /// from before.
    fn write_ended(&self, state: &mut State, told: bool) {
        if let Some(plain) = &mut state.plain {
            let before = std::mem::replace(&mut plain.status, claude::STATUS_ENDED.to_string());
            if told {
                plain.last = before;
            }
        }
        self.write_state(state);
        self.ending.store(true, Ordering::SeqCst);
    }

    /// Starts Claude again for the session it showed, on the same PTY, with
    /// the tabs still connected.
    fn start_again(self: &Arc<Self>, state: &mut State) -> Result<()> {
        let plain = state.plain.as_mut().context("not a plain Claude")?;
        let arguments = plain.again();
        let cut_off = plain.status == claude::STATUS_BUSY;
        let command = plain.command(&arguments);
        plain.mode = "resume".to_string();
        plain.status = if cut_off {
            claude::STATUS_BUSY
        } else {
            claude::STATUS_STARTING
        }
        .to_string();
        plain.since = 0;
        plain.claude = None;
        plain.started_again = Some(Instant::now());
        // Claude left the terminal as it had it: in the copy and in the
        // tab that shows it, the new one starts on a screen like a shell's.
        self.feed(state, format!("{RESET_SCREEN}\r\n").as_bytes());
        let path = self.pty_path.as_ref().context("the PTY has no name")?;
        let slave = File::options()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NOCTTY)
            .open(path)
            .with_context(|| format!("opening {}", path.display()))?;
        if let Some(settings) = &self.pty_settings {
            // SAFETY: termios call on the PTY's own descriptor.
            unsafe { libc::tcsetattr(slave.as_raw_fd(), libc::TCSANOW, settings) };
        }
        let shell = spawn_on(
            OwnedFd::from(slave),
            &Start {
                id: &self.id,
                folder: &self.folder,
                agent: self.agent_link.then_some(self.files.agent.as_path()),
                program: &command,
                keeper: Some(&self.program),
            },
        )?;
        self.shell.store(shell, Ordering::SeqCst);
        self.program_started.store(now_millis(), Ordering::SeqCst);
        self.signaled.store(false, Ordering::SeqCst);
        self.exited.store(false, Ordering::SeqCst);
        state.foreground = shell;
        let waiter = self.clone();
        std::thread::spawn(move || waiter.wait_for_shell());
        // What reads the record deletes one whose pid is gone.
        self.write_record(state);
        self.write_state(state);
        log(format!("Claude runs again as {shell}"));
        Ok(())
    }

    /// After the shell ended: its last output went into the queues; the tabs
    /// get `Exit` after it and close.
    fn finish(&self) -> ! {
        if self.ending.swap(true, Ordering::SeqCst) {
            // A Stop ends the keeper.
            loop {
                std::thread::park();
            }
        }
        log(format!(
            "the shell ended with {}",
            self.exit_code.load(Ordering::SeqCst)
        ));
        self.end(Duration::from_secs(2))
    }

    fn end(&self, wait: Duration) -> ! {
        self.tell_exit(wait);
        self.leave()
    }

    /// Gives the tabs `Exit`, and up to `wait` to take it.
    fn tell_exit(&self, wait: Duration) {
        let code = self.exit_code.load(Ordering::SeqCst);
        {
            let mut state = self.state.lock();
            // Nothing goes to a tab after its `Exit`.
            state.owner = None;
            state.snapshot_wanted = None;
            for client in &mut state.clients {
                client.role = Role::Watching;
                client.queue.push_back(Frame::message(&Message::Exit(code)));
            }
            self.wake.notify_all();
        }
        let deadline = Instant::now() + wait;
        while Instant::now() < deadline
            && self
                .state
                .lock()
                .clients
                .iter()
                .any(|client| !client.queue.is_empty())
        {
            std::thread::sleep(Duration::from_millis(20));
        }
        // The last frame leaves the queue before it's written.
        std::thread::sleep(Duration::from_millis(50));
    }

    fn leave(&self) -> ! {
        for path in [
            &self.files.record,
            &self.files.status,
            &self.files.socket,
            &self.files.agent,
            &self.files.lock,
        ] {
            if let Err(error) = remove_if_there(path) {
                log(format!("{error:#}"));
            }
        }
        std::process::exit(0)
    }
}

/// The command line of process `pid`, as `ps` shows it.
#[allow(
    clippy::disallowed_methods,
    reason = "zed-term runs without an async runtime; `ps` answers at once"
)]
fn command_line(pid: i32) -> String {
    std::process::Command::new("ps")
        .args(["-o", "args=", "-p", &pid.to_string()])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_string())
        .unwrap_or_default()
}

fn panic_text(panic: &Box<dyn std::any::Any + Send>) -> String {
    panic
        .downcast_ref::<&str>()
        .map(|text| text.to_string())
        .or_else(|| panic.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "a panic".into())
}

fn is_socket(path: &Path) -> bool {
    !path.as_os_str().is_empty()
        && fs::metadata(path).is_ok_and(|metadata| metadata.file_type().is_socket())
}

/// Points the link at `path` to `target`, in one step.
fn link(target: &Path, path: &Path) -> Result<()> {
    let temporary = path.with_extension(format!("{}.tmp", std::process::id()));
    remove_if_there(&temporary)?;
    std::os::unix::fs::symlink(target, &temporary)
        .with_context(|| format!("linking {}", temporary.display()))?;
    fs::rename(&temporary, path).with_context(|| format!("linking {}", path.display()))
}

pub fn remove_if_there(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).with_context(|| format!("removing {}", path.display())),
    }
}

/// Opens a new PTY of `size`: the keeper's end, and the end its program
/// runs on.
fn open_pty(size: Size) -> Result<(OwnedFd, OwnedFd)> {
    let mut master: RawFd = -1;
    let mut slave: RawFd = -1;
    let mut window = libc::winsize {
        ws_row: size.lines,
        ws_col: size.columns,
        ws_xpixel: size.width,
        ws_ypixel: size.height,
    };
    // SAFETY: openpty writes the two descriptors; no name or settings.
    let opened = unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut window,
        )
    };
    if opened != 0 {
        return Err(io::Error::last_os_error()).context("opening a PTY");
    }
    // SAFETY: openpty gave both descriptors to this process.
    let (master, slave) = unsafe { (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) };
    // SAFETY: fcntl and termios calls on the PTY's own descriptors.
    unsafe {
        // The shell and what it runs mustn't hold the PTY's other end.
        libc::fcntl(master.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC);
        let mut settings = std::mem::zeroed::<libc::termios>();
        if libc::tcgetattr(slave.as_raw_fd(), &mut settings) == 0 {
            // Erasing in a line takes a whole UTF-8 character, as in tmux and
            // Zed's own terminals.
            settings.c_iflag |= libc::IUTF8;
            libc::tcsetattr(slave.as_raw_fd(), libc::TCSANOW, &settings);
        }
    }
    Ok((master, slave))
}

/// The name of the terminal `slave` is.
fn tty_path(slave: &OwnedFd) -> Option<PathBuf> {
    let mut name = [0u8; 256];
    // SAFETY: writes the name into a buffer of the length given.
    let named = unsafe { libc::ttyname_r(slave.as_raw_fd(), name.as_mut_ptr().cast(), name.len()) };
    let length = name.iter().position(|byte| *byte == 0)?;
    (named == 0 && length > 0)
        .then(|| PathBuf::from(std::ffi::OsStr::from_bytes(&name[..length])))
}

fn tty_settings(slave: &OwnedFd) -> Option<libc::termios> {
    // SAFETY: termios call on the PTY's own descriptor; all zeroes is a
    // termios.
    unsafe {
        let mut settings = std::mem::zeroed::<libc::termios>();
        (libc::tcgetattr(slave.as_raw_fd(), &mut settings) == 0).then_some(settings)
    }
}

/// What a kept program starts with.
struct Start<'a> {
    /// The keeper's name, the program's `ZED_TERM_ID`.
    id: &'a str,
    folder: &'a Path,
    /// The program's `SSH_AUTH_SOCK`.
    agent: Option<&'a Path>,
    /// What runs; a login shell when empty.
    program: &'a [String],
    /// This program's file, the `ZED_TERM_PROGRAM` of a plain Claude: its
    /// hooks run it.
    keeper: Option<&'a Path>,
}

/// Starts the shell, or the program, on the PTY's end `slave`, and gives
/// its pid.
#[allow(
    clippy::disallowed_methods,
    reason = "zed-term runs without an async runtime; the shell is a child it waits for itself"
)]
fn spawn_on(slave: OwnedFd, start: &Start) -> Result<i32> {
    let Start {
        id,
        folder,
        agent,
        program,
        keeper,
    } = *start;
    let shell = std::env::var("SHELL")
        .ok()
        .filter(|shell| !shell.is_empty())
        .unwrap_or_else(|| "/bin/sh".into());
    let folder = if folder.is_dir() {
        folder.to_path_buf()
    } else {
        std::env::var_os("HOME").map_or_else(|| PathBuf::from("/"), PathBuf::from)
    };
    let mut command = match program {
        [] => {
            let mut command = std::process::Command::new(&shell);
            command.arg("-l");
            command
        }
        [program, args @ ..] => {
            let mut command = std::process::Command::new(program);
            command.args(args);
            command
        }
    };
    command
        .current_dir(&folder)
        // A shell setup that starts tmux in Zed's terminals tells them by
        // `ZED_TERM`; this terminal is kept already.
        .env_remove("ZED_TERM")
        .env("ZED_TERM_ID", id)
        .env("TERM", "xterm-256color")
        .env("COLORTERM", "truecolor")
        .stdin(Stdio::from(slave.try_clone()?))
        .stdout(Stdio::from(slave.try_clone()?))
        .stderr(Stdio::from(slave));
    if let Some(agent) = agent {
        command.env("SSH_AUTH_SOCK", agent);
    }
    if let Some(keeper) = keeper {
        command.env("ZED_TERM_PROGRAM", keeper);
    }
    // SAFETY: only async-signal-safe calls between fork and exec.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() < 0 {
                return Err(io::Error::last_os_error());
            }
            if libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
                return Err(io::Error::last_os_error());
            }
            for signal in [
                libc::SIGCHLD,
                libc::SIGHUP,
                libc::SIGINT,
                libc::SIGQUIT,
                libc::SIGTERM,
                libc::SIGALRM,
            ] {
                libc::signal(signal, libc::SIG_DFL);
            }
            Ok(())
        });
    }
    let child = command.spawn().with_context(|| {
        format!(
            "starting {}",
            program.first().map_or(shell.as_str(), String::as_str)
        )
    })?;
    Ok(child.id() as i32)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A keeper of `sh -c <program>` at `size` with its threads, as `run`
    /// makes it but for its socket: a test's tabs come through `serve`.
    fn keep(name: &str, size: Size, program: &str) -> Arc<Keeper> {
        let program = ["sh", "-c", program].map(String::from);
        keep_program(&test_folder(name), size, &program, Kind::Claude, None)
    }

    fn test_folder(name: &str) -> PathBuf {
        let folder =
            std::env::temp_dir().join(format!("zed-term-test-{}-{name}", std::process::id()));
        fs::create_dir_all(&folder).unwrap();
        folder
    }

    fn keep_program(
        folder: &Path,
        size: Size,
        program: &[String],
        kind: Kind,
        plain: Option<Plain>,
    ) -> Arc<Keeper> {
        let folder = folder.to_path_buf();
        let files = Files {
            record: folder.join("record"),
            lock: folder.join("lock"),
            socket: folder.join("socket"),
            agent: folder.join("agent"),
            log: folder.join("log"),
            status: folder.join("status"),
            state: folder.join("state"),
            environment: folder.join("state.env"),
        };
        let lock = File::create(&files.lock).unwrap();
        let (master, slave) = open_pty(size).unwrap();
        let pty_path = tty_path(&slave);
        let pty_settings = tty_settings(&slave);
        let shell = spawn_on(
            slave,
            &Start {
                id: "test-keeper",
                folder: &folder,
                agent: None,
                program,
                keeper: None,
            },
        )
        .unwrap();
        let answers = Answers::default();
        answers.0.lock().size = window_size(size);
        let (input, input_queue) = mpsc::channel();
        let (timed_work, timed_work_wakes) = UnixStream::pair().unwrap();
        timed_work.set_nonblocking(true).unwrap();
        timed_work_wakes.set_nonblocking(true).unwrap();
        let keeper = Arc::new(Keeper {
            files,
            _lock: lock,
            id: "test-keeper".into(),
            program: PathBuf::from("zed-term"),
            registry: Some(folder.join("sessions")),
            program_started: AtomicU64::new(0),
            folder,
            started: 0,
            shell: AtomicI32::new(shell),
            master,
            pty_path,
            pty_settings,
            expire: None,
            began: Instant::now(),
            input,
            input_queued: AtomicUsize::new(0),
            timed_work,
            kind,
            state: Mutex::new(State {
                term: new_term(size, SCROLLBACK, answers.clone()),
                parser: Processor::new(),
                answers,
                size,
                clients: Vec::new(),
                next_client: 0,
                owner: None,
                snapshot_wanted: None,
                unowned_since: Some(Instant::now()),
                scrollback: SCROLLBACK,
                version: 1,
                status: None,
                foreground: shell,
                status_written_at: None,
                claims: 0,
                pass_at: None,
                left_owner: None,
                plain,
                connected_once: false,
            }),
            wake: Condvar::new(),
            exited: AtomicBool::new(false),
            exit_code: AtomicI32::new(0),
            signaled: AtomicBool::new(false),
            ending: AtomicBool::new(false),
            agent_link: false,
        });
        keeper.write_state(&mut keeper.state.lock());
        let writer = keeper.clone();
        std::thread::spawn(move || writer.write_input(input_queue));
        let reader = keeper.clone();
        std::thread::spawn(move || reader.read_pty(timed_work_wakes));
        keeper
    }

    /// Reads what the keeper sends `tab` until output with `text` came.
    fn output_with(tab: &mut UnixStream, text: &[u8]) {
        loop {
            match protocol::read(tab).unwrap() {
                Some(Message::Output(bytes))
                    if bytes.windows(text.len()).any(|window| window == text) =>
                {
                    return;
                }
                Some(_) => {}
                None => panic!("the keeper closed the tab's connection"),
            }
        }
    }

    #[test]
    fn a_tab_that_gets_its_size_gets_the_screen_again_at_once() {
        let size = Size {
            columns: 52,
            lines: 48,
            width: 0,
            height: 0,
        };
        let keeper = keep(
            "size",
            size,
            "i=1; while [ $i -le 40 ]; do echo line $i; i=$((i+1)); done; exec cat",
        );
        // A tab Zed hasn't drawn yet connects and gets the screen.
        let (mut tab, served) = UnixStream::pair().unwrap();
        tab.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let served = std::thread::spawn({
            let keeper = keeper.clone();
            move || keeper.serve(served)
        });
        let hello = Hello {
            version: VERSION,
            take: true,
            tab: "tab".into(),
            ..Hello::default()
        };
        protocol::write(&mut tab, &Message::Hello(hello)).unwrap();
        output_with(&mut tab, b"line 40");
        // The program's last output for now, the echo of a key, starts the
        // keeper's longest wait, in which nothing but the tab wakes it.
        keeper.send_input(b"x".to_vec());
        output_with(&mut tab, b"x");
        std::thread::sleep(Duration::from_millis(50));

        let sized = Instant::now();
        protocol::write(&mut tab, &Message::Resize(size)).unwrap();
        output_with(&mut tab, b"line 40");
        let waited = sized.elapsed();
        assert!(
            waited < Duration::from_millis(250),
            "the screen came {waited:?} after the tab's size"
        );

        drop(tab);
        served.join().unwrap();
        // SAFETY: ends the test's own child.
        unsafe { libc::kill(keeper.shell(), libc::SIGKILL) };
        fs::remove_dir_all(&keeper.folder).unwrap();
    }

    const SESSION: &str = "0b4f9c1e-2d7a-4e7b-9c3a-6f1d2e3a4b5c";
    const CLEARED: &str = "7a1c2d3e-4f50-4a6b-8c7d-9e0f1a2b3c4d";
    const SOURCE: &str = "3c2b1a09-8f7e-4d6c-b5a4-392817161514";

    fn plain_options(program: &[&str]) -> Options {
        Options {
            id: "claude-test".into(),
            folder: "/tmp".into(),
            size: UNKNOWN_SIZE,
            scrollback: SCROLLBACK,
            kind: Kind::ClaudePlain,
            title: None,
            program: program.iter().map(|argument| argument.to_string()).collect(),
            session: SESSION.into(),
            launcher: Some("/home/me/launch.sh".into()),
            expire: None,
            seen: 0,
        }
    }

    #[test]
    fn a_plain_claudes_options_say_how_it_starts() {
        let plain = |program: &[&str]| Plain::of(&plain_options(program)).unwrap().unwrap();
        let new = plain(&["new", SESSION]);
        assert_eq!((new.mode.as_str(), new.source.as_str()), ("new", ""));
        assert_eq!(new.session, SESSION);
        assert_eq!(new.status, claude::STATUS_STARTING);
        assert_eq!(
            new.command(&["new".to_string(), SESSION.to_string()]),
            ["sh", "/home/me/launch.sh", "new", SESSION]
        );
        let fork = plain(&["fork", SESSION, SOURCE]);
        assert_eq!((fork.mode.as_str(), fork.source.as_str()), ("fork", SOURCE));
        // A session that goes on with work that was cut off counts as
        // working before Claude says so, and a copy stays one.
        let cut_off = plain(&["resume", SESSION, "--saved-env", "--continue", "--fork-of", SOURCE]);
        assert_eq!(cut_off.status, claude::STATUS_BUSY);
        assert_eq!((cut_off.mode.as_str(), cut_off.source.as_str()), ("resume", SOURCE));
        assert_eq!(plain(&["resume", SESSION]).status, claude::STATUS_STARTING);

        let refused = |options: Options| Plain::of(&options).is_err();
        assert!(refused(plain_options(&[])));
        assert!(refused(plain_options(&["new"])));
        assert!(refused(plain_options(&["new", CLEARED])));
        assert!(refused(plain_options(&["fork", SESSION])));
        assert!(refused(plain_options(&["attach", SESSION])));
        assert!(refused(plain_options(&["resume", SESSION, "--fork-of", "../x"])));
        assert!(refused(Options {
            launcher: None,
            ..plain_options(&["new", SESSION])
        }));
        assert!(refused(Options {
            session: String::new(),
            ..plain_options(&["new", SESSION])
        }));
        // Other kinds take any program.
        let terminal = Options {
            kind: Kind::Terminal,
            ..plain_options(&[])
        };
        assert!(Plain::of(&terminal).unwrap().is_none());
    }

    #[test]
    fn a_plain_claude_follows_its_registry_file() {
        let mut plain = Plain::of(&plain_options(&["fork", SESSION, SOURCE]))
            .unwrap()
            .unwrap();
        // Before Claude wrote the file, it shows what it was started for.
        plain.follow(None);
        assert_eq!((plain.session.as_str(), plain.status.as_str()), (SESSION, "starting"));
        let mut registry = Registry {
            session: SESSION.into(),
            status: "busy".into(),
            since: 5,
            ..Registry::default()
        };
        plain.follow(Some(&registry));
        assert_eq!((plain.status.as_str(), plain.since), ("busy", 5));
        assert_eq!(plain.source, SOURCE);
        // A signal ends it while it works: it goes on, as the copy it is.
        assert_eq!(
            plain.again(),
            ["resume", SESSION, "--saved-env", "--continue", "--fork-of", SOURCE]
        );
        // `/clear` gives it another session, which is no copy.
        registry.session = CLEARED.into();
        registry.status = "idle".into();
        plain.follow(Some(&registry));
        assert_eq!((plain.session.as_str(), plain.source.as_str()), (CLEARED, ""));
        assert_eq!(plain.again(), ["resume", CLEARED, "--saved-env"]);
        // The file went, as when Claude ends: what it said last stays.
        plain.follow(None);
        assert_eq!((plain.session.as_str(), plain.status.as_str()), (CLEARED, "idle"));
        let state = plain.state_file(7, 2, Path::new("/project"), Path::new("/bin/zed-term"), 9);
        assert_eq!(
            (state.session.as_str(), state.pid, state.tabs, state.mode.as_str()),
            (CLEARED, 7, 2, "fork")
        );
    }

    #[test]
    fn a_stop_is_refused_while_what_it_asks_for_does_not_hold() {
        let facts = |session_shown, idle, command_runs, tabs| StopFacts {
            session_shown,
            idle,
            command_runs,
            tabs,
        };
        let plain_stop = Stop::default();
        // The Stop button: nothing holds it but another session.
        let shown_tab = vec![("tab-1", "mine")];
        assert_eq!(stop_refusal(&plain_stop, &facts(true, false, true, shown_tab.clone())), None);
        assert_eq!(
            stop_refusal(&plain_stop, &facts(false, true, false, Vec::new())),
            Some("moved")
        );
        // Closing a tab of an idle session.
        let closing = Stop {
            idle: true,
            tabs: Some(vec!["tab-1".into()]),
            ..Stop::default()
        };
        assert_eq!(stop_refusal(&closing, &facts(true, true, false, shown_tab.clone())), None);
        assert_eq!(stop_refusal(&closing, &facts(true, true, false, Vec::new())), None);
        assert_eq!(
            stop_refusal(&closing, &facts(true, false, false, shown_tab.clone())),
            Some("busy")
        );
        // A tab that connected meanwhile, also one of the same Zed.
        assert_eq!(
            stop_refusal(
                &closing,
                &facts(true, true, false, vec![("tab-1", "mine"), ("tab-2", "mine")])
            ),
            Some("shown")
        );
        // Another session comes before the rest.
        assert_eq!(
            stop_refusal(&closing, &facts(false, false, false, vec![("tab-2", "mine")])),
            Some("moved")
        );
        // An empty list of tabs: only while no tab is connected.
        let unshown = Stop {
            tabs: Some(Vec::new()),
            ..Stop::default()
        };
        assert_eq!(stop_refusal(&unshown, &facts(true, false, false, Vec::new())), None);
        assert_eq!(
            stop_refusal(&unshown, &facts(true, false, false, shown_tab.clone())),
            Some("shown")
        );
        // `--only-for`, as before.
        let only_for = Stop {
            only_for: Some("mine".into()),
            ..Stop::default()
        };
        assert_eq!(stop_refusal(&only_for, &facts(true, true, false, shown_tab.clone())), None);
        assert_eq!(
            stop_refusal(&only_for, &facts(true, false, true, shown_tab)),
            Some("busy")
        );
        assert_eq!(
            stop_refusal(&only_for, &facts(true, true, false, vec![("tab-9", "theirs")])),
            Some("shown")
        );
    }

    /// A stand-in for the launcher and Claude: it registers the session it
    /// gets as Claude does, says what it was started with, and reads.
    fn stub_launcher(folder: &Path) -> PathBuf {
        let sessions = folder.join("sessions");
        fs::create_dir_all(&sessions).unwrap();
        let launcher = folder.join("launch.sh");
        fs::write(
            &launcher,
            format!(
                "printf '{{\"sessionId\":\"%s\",\"status\":\"idle\",\"statusUpdatedAt\":1}}' \"$2\" \\\n  \
                 > '{}'/$$.json\necho \"started $*\"\nexec cat\n",
                sessions.display()
            ),
        )
        .unwrap();
        launcher
    }

    fn register(keeper: &Keeper, session: &str, status: &str) {
        let Some(folder) = &keeper.registry else {
            panic!("no registry folder");
        };
        let path = folder.join(format!("{}.json", keeper.shell()));
        let text = format!(
            r#"{{"sessionId":"{session}","status":"{status}","statusUpdatedAt":{}}}"#,
            now_millis()
        );
        claude::write_whole(&path, &text).unwrap();
    }

    /// Connects a tab for `session` and gives its end and the thread that
    /// serves it.
    fn connect(
        keeper: &Arc<Keeper>,
        tab: &str,
        session: &str,
    ) -> (UnixStream, std::thread::JoinHandle<()>) {
        let (mut stream, served) = UnixStream::pair().unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let served = std::thread::spawn({
            let keeper = keeper.clone();
            move || keeper.serve(served)
        });
        let hello = Hello {
            version: VERSION,
            take: true,
            install: "mine".into(),
            tab: tab.into(),
            session: session.into(),
            ..Hello::default()
        };
        protocol::write(&mut stream, &Message::Hello(hello)).unwrap();
        (stream, served)
    }

    fn stop_answer(keeper: &Arc<Keeper>, stop: Stop) -> Message {
        let (mut stream, served) = UnixStream::pair().unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        protocol::write(&mut stream, &Message::Stop(stop)).unwrap();
        let served = std::thread::spawn({
            let keeper = keeper.clone();
            move || keeper.serve(served)
        });
        let answer = protocol::read(&mut stream).unwrap().unwrap();
        served.join().unwrap();
        answer
    }

    fn wait_until(what: &str, mut holds: impl FnMut() -> bool) -> Duration {
        let began = Instant::now();
        while !holds() {
            assert!(began.elapsed() < Duration::from_secs(10), "{what} didn't come");
            std::thread::sleep(Duration::from_millis(10));
        }
        began.elapsed()
    }

    #[test]
    fn a_plain_claudes_keeper_checks_the_session_and_starts_claude_again() {
        let folder = test_folder("plain");
        let launcher = stub_launcher(&folder);
        let mut options = plain_options(&["fork", SESSION, SOURCE]);
        options.launcher = Some(launcher);
        let plain = Plain::of(&options).unwrap().unwrap();
        let command = plain.command(&options.program);
        let keeper = keep_program(&folder, UNKNOWN_SIZE, &command, Kind::ClaudePlain, Some(plain));
        let state_file = || StateFile::read(&keeper.files.state).unwrap();
        let first = keeper.shell();

        // The state file is there from the start, and follows the registry.
        assert_eq!(
            (state_file().session.as_str(), state_file().pid, state_file().tabs),
            (SESSION, first, 0)
        );
        wait_until("the registry's status", || state_file().status == "idle");
        assert_eq!((state_file().mode.as_str(), state_file().source.as_str()), ("fork", SOURCE));

        // A tab for another session is turned away; one for this session,
        // and one that names none, connect.
        let (mut other, served) = connect(&keeper, "tab-0", CLEARED);
        assert_eq!(protocol::read(&mut other).unwrap(), Some(Message::Moved));
        served.join().unwrap();
        let (mut tab, tab_served) = connect(&keeper, "tab-1", SESSION);
        output_with(&mut tab, b"started fork");
        assert_eq!(state_file().tabs, 1);

        // A Stop for another session, for an idle Claude while it works,
        // and for tabs that aren't all that are connected, is refused.
        let refused = |stop: Stop| match stop_answer(&keeper, stop) {
            Message::NotStopped(reason) => reason,
            other => panic!("the keeper answered {other:?}"),
        };
        assert_eq!(
            refused(Stop {
                session: CLEARED.into(),
                ..Stop::default()
            }),
            "moved"
        );
        assert_eq!(
            refused(Stop {
                session: SESSION.into(),
                idle: true,
                tabs: Some(vec!["tab-9".into()]),
                ..Stop::default()
            }),
            "shown"
        );
        register(&keeper, SESSION, "busy");
        assert_eq!(
            refused(Stop {
                session: SESSION.into(),
                idle: true,
                tabs: Some(vec!["tab-1".into()]),
                ..Stop::default()
            }),
            "busy"
        );

        // `/clear`: the same Claude shows another session. The keeper says
        // so at once to a tab and a Stop, and in its state file within the
        // second it reads the registry at.
        register(&keeper, CLEARED, "busy");
        let (mut late, served) = connect(&keeper, "tab-2", SESSION);
        assert_eq!(protocol::read(&mut late).unwrap(), Some(Message::Moved));
        served.join().unwrap();
        assert_eq!(
            refused(Stop {
                session: SESSION.into(),
                ..Stop::default()
            }),
            "moved"
        );
        let followed = wait_until("the new session", || state_file().session == CLEARED);
        assert!(followed < Duration::from_millis(1500), "followed after {followed:?}");
        assert_eq!((state_file().status.as_str(), state_file().source.as_str()), ("busy", ""));

        // A signal ends Claude while it works: it starts again for the
        // session it showed, told to go on, with the tab still connected.
        let waiter = keeper.clone();
        std::thread::spawn(move || waiter.wait_for_shell());
        // SAFETY: ends the test's own child.
        unsafe { libc::kill(first, libc::SIGKILL) };
        output_with(
            &mut tab,
            format!("started resume {CLEARED} --saved-env --continue").as_bytes(),
        );
        let second = keeper.shell();
        assert_ne!(second, first);
        wait_until("the new pid", || state_file().pid == second);
        assert_eq!(Record::read(&keeper.files.record).unwrap().shell, second);
        assert_eq!((state_file().mode.as_str(), state_file().tabs), ("resume", 1));
        wait_until("the registry's status", || state_file().status == "idle");

        // The keeper would end the test's process with its Claude.
        keeper.ending.store(true, Ordering::SeqCst);
        drop(tab);
        tab_served.join().unwrap();
        // SAFETY: ends the test's own child.
        unsafe { libc::kill(second, libc::SIGKILL) };
        fs::remove_dir_all(&keeper.folder).unwrap();
    }
}
