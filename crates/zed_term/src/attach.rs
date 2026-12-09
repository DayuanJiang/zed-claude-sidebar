//! `zed-term attach`: shows a kept terminal in the Zed tab it runs in,
//! starting its keeper for a new one, and `zed-term stop`.

use crate::files::{Files, Record};
use crate::keeper::remove_if_there;
use crate::protocol::{self, Hello, Message, Size, Stop, VERSION};
use crate::{Kind, RESET_SCREEN};
use anyhow::{Context as _, Result};
use std::ffi::OsString;
use std::fs::File;
use std::io::{self, BufRead as _, Read as _, Write as _};
use std::os::fd::{AsRawFd as _, IntoRawFd as _};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt as _;
use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

#[derive(Clone)]
pub struct Options {
    pub id: String,
    pub install: String,
    pub process: String,
    pub tab: String,
    /// Start the terminal when it isn't kept.
    pub new: bool,
    /// Show it here also when another tab does.
    pub take: bool,
    /// The tab's connection dropped and came back.
    pub again: bool,
    /// Lines of scrollback a new terminal keeps.
    pub scrollback: Option<usize>,
    /// End with the program's exit code; otherwise with 0, which closes
    /// the tab.
    pub pass_exit: bool,
    pub kind: Kind,
    /// The title a new one starts with.
    pub title: Option<String>,
    /// The program a new one runs; a login shell when empty.
    pub program: Vec<String>,
    /// The Claude session the tab is for, which a keeper of a plain Claude
    /// checks; empty for any.
    pub session: String,
}

/// Why a keeper that was asked for a session didn't take the tab.
pub enum Missed {
    /// Its Claude shows another session by now.
    Moved,
    /// No keeper answers under the name.
    Gone,
    /// The keeper speaks another version, and says so in these words.
    Refused(String),
}

/// How long a keeper has to answer a Hello that names a session.
const FIRST_ANSWER: Duration = Duration::from_secs(5);

/// A tab's connection to a keeper that got its Hello.
struct Tab {
    reader: UnixStream,
    writer: Arc<Mutex<UnixStream>>,
    /// The tab's size as the Hello said it.
    size: Size,
    /// What the keeper said first, read already for a Hello that named a
    /// session.
    first: Option<io::Result<Option<Message>>>,
}

pub fn run(options: Options) -> Result<()> {
    let files = Files::of(&options.id)?;
    size_changes()?;
    let size = tty_size();
    let ended = if options.kind == Kind::ClaudePlain {
        "This session stopped. Open it again from the sidebar."
    } else if options.again {
        "This terminal ended while the connection was away."
    } else {
        "This terminal ended. Start a new one with >_ on its project."
    };
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut started = false;
    let stream = loop {
        if let Some(stream) = connect(&files) {
            break stream;
        }
        if !options.new {
            note(options.kind, ended);
        }
        if !started {
            start_keeper(&files, keeper_arguments(&options, size)?, None)?;
            started = true;
        }
        if Instant::now() > deadline {
            note(options.kind, &format!(
                "The terminal's keeper didn't start; its log is {}.",
                files.log.display()
            ));
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    match greet(stream, &options)? {
        Some(tab) => show_tab(tab, &options, &files),
        // The tab ends as with a dropped connection, and what Zed runs for
        // it then looks for the session again (`zed-term claude`).
        None if options.pass_exit => std::process::exit(255),
        None => note(
            options.kind,
            "This session runs elsewhere by now. Open it again from the sidebar.",
        ),
    }
}

/// Shows what the keeper `options.id` runs in this tab and ends with it,
/// calling `accepted` once the keeper took the tab; gives back only when it
/// didn't.
pub fn show(options: Options, accepted: impl FnOnce()) -> Result<Missed> {
    let files = Files::of(&options.id)?;
    size_changes()?;
    let Some(stream) = connect(&files) else {
        return Ok(Missed::Gone);
    };
    match greet(stream, &options) {
        Ok(Some(tab)) => {
            match &tab.first {
                // The keeper ended before it said anything.
                Some(Ok(None) | Err(_)) => return Ok(Missed::Gone),
                Some(Ok(Some(Message::Refused(reason)))) => {
                    return Ok(Missed::Refused(reason.clone()));
                }
                _ => {}
            }
            accepted();
            show_tab(tab, &options, &files)
        }
        Ok(None) => Ok(Missed::Moved),
        Err(_) => Ok(Missed::Gone),
    }
}

/// A connection to the keeper of `files`. Its record may be gone while it
/// runs: a script that reads the records deletes those whose program
/// ended, as that of a Claude the keeper starts again.
fn connect(files: &Files) -> Option<UnixStream> {
    let socket = Record::read(&files.record)
        .map_or_else(|_| files.socket.clone(), |record| record.socket);
    UnixStream::connect(socket).ok()
}

/// Says hello for the tab; `None` when the keeper's Claude shows another
/// session than the one the tab is for.
fn greet(stream: UnixStream, options: &Options) -> Result<Option<Tab>> {
    greet_within(stream, options, FIRST_ANSWER)
}

fn greet_within(stream: UnixStream, options: &Options, wait: Duration) -> Result<Option<Tab>> {
    let mut reader = stream.try_clone()?;
    let writer = Arc::new(Mutex::new(stream));
    let agent = std::env::var("SSH_AUTH_SOCK").unwrap_or_default();
    // Zed may have drawn the tab while the keeper started.
    let size = tty_size();
    send(
        &writer,
        &Message::Hello(Hello {
            version: VERSION,
            size,
            take: options.take,
            install: options.install.clone(),
            process: options.process.clone(),
            tab: options.tab.clone(),
            agent,
            session: options.session.clone(),
        }),
    )?;
    let first = if options.session.is_empty() {
        None
    } else {
        // What opens a session holds the session's lock while it waits for
        // this answer: a keeper that took the connection and says nothing
        // counts as gone, and doesn't hold every other tab of the session
        // off with it.
        set_read_wait(&reader, Some(wait))?;
        let first = protocol::read(&mut reader);
        set_read_wait(&reader, None)?;
        match first {
            Ok(Some(Message::Moved)) => return Ok(None),
            first => Some(first),
        }
    };
    Ok(Some(Tab {
        reader,
        writer,
        size,
        first,
    }))
}

/// Sets how long a read from the keeper waits. macOS refuses that with
/// EINVAL for a socket whose other end closed, as a keeper's after `Moved`:
/// a read from it ends at once whatever the wait, so that is no failure.
fn set_read_wait(reader: &UnixStream, wait: Option<Duration>) -> io::Result<()> {
    match reader.set_read_timeout(wait) {
        Err(error) if error.kind() == io::ErrorKind::InvalidInput => Ok(()),
        set => set,
    }
}

fn show_tab(tab: Tab, options: &Options, files: &Files) -> ! {
    let Tab {
        mut reader,
        writer,
        size,
        mut first,
    } = tab;
    let raw = Raw::enter();
    let watching = Arc::new(AtomicBool::new(false));
    {
        let writer = writer.clone();
        let watching = watching.clone();
        let kind = options.kind;
        std::thread::spawn(move || forward_input(&writer, &watching, kind));
    }
    std::thread::spawn(move || forward_size(&writer, size));
    let mut stdout = io::stdout().lock();
    let unexpected = format!(
        "The terminal's keeper stopped unexpectedly; its log is {}.",
        files.log.display()
    );
    loop {
        let message = match first.take() {
            Some(first) => first,
            None => protocol::read(&mut reader),
        };
        let shown = match message {
            Ok(Some(Message::Output(bytes))) => stdout.write_all(&bytes),
            Ok(Some(Message::Watching(text))) => {
                watching.store(true, Ordering::SeqCst);
                stdout.write_all(&watch_screen(options.kind, &text))
            }
            // The snapshot that follows draws the screen.
            Ok(Some(Message::Showing)) => {
                watching.store(false, Ordering::SeqCst);
                Ok(())
            }
            Ok(Some(Message::Exit(code))) => {
                drop(raw);
                std::process::exit(if options.pass_exit { code } else { 0 });
            }
            Ok(Some(Message::Refused(reason))) => {
                drop(raw);
                note(options.kind, &reason);
            }
            Ok(Some(_)) => Ok(()),
            Ok(None) | Err(_) => {
                drop(raw);
                // A tab that ends with its program's code, as Claude's does,
                // ends as with a dropped connection, and Zed starts its ssh
                // again, which starts a keeper again.
                if options.pass_exit {
                    eprintln!("{unexpected}");
                    std::process::exit(255);
                }
                note(options.kind, &unexpected);
            }
        };
        if shown.and_then(|()| stdout.flush()).is_err() {
            // The tab's connection went.
            drop(raw);
            std::process::exit(0);
        }
    }
}

fn send(writer: &Mutex<UnixStream>, message: &Message) -> io::Result<()> {
    let mut stream = writer.lock().map_err(|_| io::Error::other("a writer failed"))?;
    protocol::write(&mut *stream, message)
}

/// Sends what the tab types; while another tab shows the terminal, only
/// Enter, which takes it over. Ctrl+Z in the tab of a plain Claude closes
/// the tab and never reaches Claude: without a shell above it Claude prints
/// "Claude Code is suspended. Run `fg` to bring it back." and takes no
/// input until a SIGCONT nobody would send.
fn forward_input(writer: &Mutex<UnixStream>, watching: &AtomicBool, kind: Kind) {
    let mut stdin = io::stdin().lock();
    let mut buffer = vec![0; 1 << 16];
    let mut keys = KeyFinder::default();
    loop {
        let count = match stdin.read(&mut buffer) {
            Ok(0) => std::process::exit(0),
            Ok(count) => count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => std::process::exit(0),
        };
        let bytes = &buffer[..count];
        let is_watching = watching.load(Ordering::SeqCst);
        let looked_for: &[Key] = match (is_watching, kind == Kind::ClaudePlain) {
            (true, true) => &[Key::Enter, Key::Suspend],
            (true, false) => &[Key::Enter],
            (false, true) => &[Key::Suspend],
            (false, false) => &[],
        };
        let found = if looked_for.is_empty() {
            None
        } else {
            keys.feed(bytes, looked_for)
        };
        let sent = match found {
            Some((Key::Suspend, began)) => {
                if !is_watching
                    && let Some(before) = bytes.get(..began).filter(|before| !before.is_empty())
                    && let Err(error) = send(writer, &Message::Input(before.to_vec()))
                {
                    eprintln!("zed-term: {error}");
                }
                close_tab()
            }
            Some((Key::Enter, _)) => {
                keys = KeyFinder::default();
                watching.store(false, Ordering::SeqCst);
                send(writer, &Message::TakeOver)
            }
            None if is_watching => Ok(()),
            None => send(writer, &Message::Input(bytes.to_vec())),
        };
        if sent.is_err() {
            return;
        }
    }
}

/// Ends the tab from the thread that reads what it types, leaving its
/// terminal as a shell wants it: the tab may be one of another terminal
/// program, which goes on after this.
fn close_tab() -> ! {
    let reset = RESET_SCREEN.as_bytes();
    // SAFETY: writes to this process's own output. The thread that shows
    // the keeper's output holds the lock of `io::stdout` while it waits for
    // more, so this goes around it.
    unsafe { libc::write(libc::STDOUT_FILENO, reset.as_ptr().cast(), reset.len()) };
    restore_tty();
    std::process::exit(0)
}

/// How long a size stays before a tab that had another tells the keeper,
/// and how often the size is read when no SIGWINCH tells of a change.
const SIZE_STAYS: Duration = Duration::from_millis(100);

/// Where the handler of SIGWINCH writes, see `watch_size_changes`.
static SIZE_CHANGES: AtomicI32 = AtomicI32::new(-1);

extern "C" fn size_changed(_signal: libc::c_int) {
    // SAFETY: write is async-signal-safe. The socket doesn't block, and has
    // room: one SIGWINCH waits at a time, and `forward_size` reads what
    // came at each one.
    unsafe {
        libc::write(
            SIZE_CHANGES.load(Ordering::Relaxed),
            [0u8].as_ptr().cast(),
            1,
        )
    };
}

/// What `watch_size_changes` gave, once for the process: a tab may try
/// several keepers.
static SIZE_WATCH: OnceLock<UnixStream> = OnceLock::new();

fn size_changes() -> Result<&'static UnixStream> {
    if let Some(changes) = SIZE_WATCH.get() {
        return Ok(changes);
    }
    let changes = watch_size_changes()?;
    Ok(SIZE_WATCH.get_or_init(|| changes))
}

/// Gives a socket that has something to read when the tab's terminal
/// changed its size: the terminal tells the program in front of it with
/// SIGWINCH. Until 2026-11-19 the size was only read every 0.1 s.
fn watch_size_changes() -> Result<UnixStream> {
    let (changes, handler_end) = UnixStream::pair().context("opening a socket pair")?;
    handler_end.set_nonblocking(true)?;
    changes.set_read_timeout(Some(SIZE_STAYS))?;
    SIZE_CHANGES.store(handler_end.into_raw_fd(), Ordering::Relaxed);
    // SAFETY: the handler only writes to a socket this process keeps open.
    // Calls it interrupts start again, as without a handler.
    unsafe {
        let mut action = std::mem::zeroed::<libc::sigaction>();
        action.sa_sigaction = size_changed as *const () as libc::sighandler_t;
        action.sa_flags = libc::SA_RESTART;
        libc::sigemptyset(&mut action.sa_mask);
        if libc::sigaction(libc::SIGWINCH, &action, std::ptr::null_mut()) != 0 {
            return Err(io::Error::last_os_error()).context("watching the terminal's size");
        }
    }
    Ok(changes)
}

/// Tells the keeper the tab's size when it changes. The first size goes at
/// once: a tab gets it when Zed draws it, with its box in place
/// (`Terminal::hold_size` in Zed), and the keeper then sends the screen for
/// it. A later one goes once it stayed for a moment, as while a window's
/// edge is dragged. Until 2026-11-19 the first one waited as well, with the
/// size read every 0.1 s: 100 to 200 ms in which a tab that connected
/// before Zed drew it showed the screen laid out for no size (the last 6
/// rows of Claude's screen at the top of the tab, 10 of 10 clicks on "+"
/// with a session started ahead, on a test instance).
fn forward_size(writer: &Mutex<UnixStream>, mut last: Size) {
    let mut changes = SIZE_WATCH.get();
    let mut seen = last;
    // The size is the one read before a whole `SIZE_STAYS`.
    let mut waited = false;
    let mut buffer = [0; 64];
    loop {
        let size = tty_size();
        let stayed = waited && size == seen;
        seen = size;
        if size_goes(size, stayed, last) {
            last = size;
            if send(writer, &Message::Resize(size)).is_err() {
                return;
            }
        }
        let read = match &mut changes {
            Some(changes) => changes.read(&mut buffer),
            None => Ok(0),
        };
        waited = match read {
            // The size changed.
            Ok(count) if count > 0 => false,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => false,
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                true
            }
            // Without the socket the size is read as often as before it.
            _ => {
                std::thread::sleep(SIZE_STAYS);
                true
            }
        };
    }
}

/// Whether `size`, which the tab's terminal has now, goes to the keeper,
/// which has `last`; `stayed` when it had it `SIZE_STAYS` ago too.
fn size_goes(size: Size, stayed: bool, last: Size) -> bool {
    size.is_known() && size != last && (stayed || !last.is_known())
}

/// A key the user pressed, as `KeyFinder` tells it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Key {
    Enter,
    /// Ctrl+Z: the byte 0x1a, and what terminals with the kitty keyboard
    /// protocol or xterm's `modifyOtherKeys` send for it, `ESC [ 122 ; 5 u`
    /// and `ESC [ 27 ; 5 ; 122 ~`. Zed's terminal sends the byte.
    Suspend,
}

/// Finds keys the user pressed in what a tab reads: an Enter is a carriage
/// return outside escape sequences, such as late answers to queries the
/// owner's program sent, and outside a bracketed paste, whose line ends Zed
/// sends as carriage returns too.
#[derive(Default)]
struct KeyFinder {
    state: Find,
    in_paste: bool,
    parameters: Vec<u8>,
}

#[derive(Default, Clone, Copy, PartialEq, Eq)]
enum Find {
    #[default]
    Ground,
    Escape,
    Csi,
    String,
    StringEscape,
    SingleShift,
}

impl KeyFinder {
    /// The first of `keys` in `bytes`, and where in them it begins: 0 for a
    /// sequence that began in the bytes fed before.
    fn feed(&mut self, bytes: &[u8], keys: &[Key]) -> Option<(Key, usize)> {
        let mut began = 0;
        for (index, &byte) in bytes.iter().enumerate() {
            let mut key = None;
            self.state = match self.state {
                Find::Ground => {
                    began = index;
                    match byte {
                        0x1b => Find::Escape,
                        b'\r' if !self.in_paste => {
                            key = Some(Key::Enter);
                            Find::Ground
                        }
                        0x1a if !self.in_paste => {
                            key = Some(Key::Suspend);
                            Find::Ground
                        }
                        _ => Find::Ground,
                    }
                }
                Find::Escape => match byte {
                    b'[' => {
                        self.parameters.clear();
                        Find::Csi
                    }
                    b']' | b'P' | b'_' | b'^' | b'X' => Find::String,
                    b'O' => Find::SingleShift,
                    _ => Find::Ground,
                },
                Find::Csi if (0x40..=0x7e).contains(&byte) => {
                    match (byte, self.parameters.as_slice()) {
                        (b'~', b"200") => self.in_paste = true,
                        (b'~', b"201") => self.in_paste = false,
                        (b'u', b"122;5") | (b'~', b"27;5;122") if !self.in_paste => {
                            key = Some(Key::Suspend)
                        }
                        _ => {}
                    }
                    Find::Ground
                }
                Find::Csi => {
                    if self.parameters.len() < 16 {
                        self.parameters.push(byte);
                    }
                    Find::Csi
                }
                Find::String => match byte {
                    0x07 => Find::Ground,
                    0x1b => Find::StringEscape,
                    _ => Find::String,
                },
                Find::StringEscape => {
                    if byte == b'\\' {
                        Find::Ground
                    } else {
                        Find::String
                    }
                }
                Find::SingleShift => Find::Ground,
            };
            if let Some(key) = key
                && keys.contains(&key)
            {
                return Some((key, began));
            }
        }
        None
    }
}

/// What a tab shows while another one shows the terminal: it puts back the
/// modes the owner's program left that make input of their own (mouse and
/// focus reports) or would hide the note, and turns on bracketed paste so
/// that a paste is told from Enter. The keeper then draws the terminal's
/// screen with the note under it, as it changes, on the alternate screen,
/// which leaves the tab's own scrollback as it was.
fn watch_screen(kind: Kind, text: &str) -> Vec<u8> {
    let text = if text.is_empty() {
        kind.watching_note()
    } else {
        text
    };
    let title = kind.watching_title();
    format!(
        "\x18\x1b[?1049l\x1b[?2026l\x1b[r\x1b[?6l\x1b[4l\x1b[?7h\x1b(B\x0f\x1b[0m\x1b]8;;\x1b\\\
         \x1b[0 q\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1005l\x1b[?1006l\x1b[?1015l\
         \x1b[?1004l\x1b[?1l\x1b>\x1b[?2004h\x1b[?1049h\x1b[?25l\x1b[H\x1b[2J\x1b[999;1H\
         \x1b[7m{text}\x1b[0m\x1b]2;{title}\x07"
    )
    .into_bytes()
}

/// Shows `text` in place of the terminal until Enter closes the tab.
pub fn note(kind: Kind, text: &str) -> ! {
    print!(
        "\x1b]2;{}\x07{text}\r\nPress Enter to close.",
        kind.message_title()
    );
    if let Err(error) = io::stdout().flush() {
        eprintln!("zed-term: {error}");
    }
    let mut line = String::new();
    if let Err(error) = io::stdin().lock().read_line(&mut line) {
        eprintln!("zed-term: {error}");
    }
    std::process::exit(0)
}

#[allow(
    clippy::disallowed_methods,
    reason = "zed-term runs without an async runtime; the keeper outlives this process"
)]
/// Starts `zed-term keep` with `arguments` as a process of its own that
/// logs to the log of `files`. With `config`, its `CLAUDE_CONFIG_DIR` is
/// that one, and none for an empty one: a session that starts again has
/// the one it first started with.
pub fn start_keeper(
    files: &Files,
    arguments: Vec<OsString>,
    config: Option<&str>,
) -> Result<std::process::Child> {
    let program = std::env::current_exe().context("finding this program")?;
    let log = File::options()
        .create(true)
        .append(true)
        .open(&files.log)
        .with_context(|| format!("opening {}", files.log.display()))?;
    let mut command = std::process::Command::new(program);
    match config {
        Some("") => {
            command.env_remove("CLAUDE_CONFIG_DIR");
        }
        Some(config) => {
            command.env("CLAUDE_CONFIG_DIR", config);
        }
        None => {}
    }
    command
        .arg("keep")
        .args(arguments)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(log));
    // SAFETY: setsid is async-signal-safe. A session of its own keeps the
    // keeper from the hangup of this tab's SSH session.
    unsafe {
        command.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    command.spawn().context("starting the keeper")
}

/// What `zed-term keep` takes for the terminal a tab starts with `--new`,
/// in the tab's folder.
fn keeper_arguments(options: &Options, size: Size) -> Result<Vec<OsString>> {
    let folder = std::env::current_dir().context("reading the folder")?;
    let mut arguments: Vec<OsString> = vec![options.id.clone().into(), folder.into()];
    arguments.extend(
        [size.columns, size.lines, size.width, size.height]
            .map(|number| OsString::from(number.to_string())),
    );
    arguments.extend(options.scrollback.map(|lines| OsString::from(lines.to_string())));
    arguments.extend(["--kind".into(), options.kind.name().into()]);
    if let Some(title) = &options.title {
        arguments.extend(["--title".into(), title.into()]);
    }
    if !options.program.is_empty() {
        arguments.push("--".into());
        arguments.extend(options.program.iter().map(OsString::from));
    }
    Ok(arguments)
}

pub fn tty_size() -> Size {
    let mut window = libc::winsize {
        ws_row: 0,
        ws_col: 0,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: reads the size of this process's terminal.
    unsafe { libc::ioctl(io::stdin().as_raw_fd(), libc::TIOCGWINSZ as _, &mut window) };
    Size {
        columns: window.ws_col,
        lines: window.ws_row,
        width: window.ws_xpixel,
        height: window.ws_ypixel,
    }
}

/// Raw input and output on the tab's terminal while it's alive: bytes go
/// through as they are, both ways.
struct Raw(Option<libc::termios>);

impl Raw {
    fn enter() -> Raw {
        let fd = io::stdin().as_raw_fd();
        // SAFETY: termios calls on this process's terminal.
        unsafe {
            let mut original = std::mem::zeroed::<libc::termios>();
            if libc::tcgetattr(fd, &mut original) != 0 {
                return Raw(None);
            }
            let mut raw = original;
            libc::cfmakeraw(&mut raw);
            libc::tcsetattr(fd, libc::TCSANOW, &raw);
            if let Ok(mut cooked) = COOKED.lock() {
                *cooked = Some(original);
            }
            Raw(Some(original))
        }
    }
}

impl Drop for Raw {
    fn drop(&mut self) {
        if let Some(original) = &self.0 {
            // SAFETY: as in `enter`.
            unsafe { libc::tcsetattr(io::stdin().as_raw_fd(), libc::TCSANOW, original) };
        }
    }
}

/// The settings of the tab's terminal from before `Raw`, for the thread
/// that ends the tab without the `Raw` of the one that shows it.
static COOKED: Mutex<Option<libc::termios>> = Mutex::new(None);

fn restore_tty() {
    if let Ok(cooked) = COOKED.lock()
        && let Some(original) = &*cooked
    {
        // SAFETY: as in `Raw::enter`.
        unsafe { libc::tcsetattr(io::stdin().as_raw_fd(), libc::TCSANOW, original) };
    }
}

/// `zed-term stop <id> [--session <id>] [--idle] [--tabs <tab>,<tab>...]
/// [--only-for <install>]`: prints `stopped`, `gone`, `busy` (a command runs
/// in it, or Claude works), `shown` (a tab of another Zed shows it, or one
/// that `--tabs` doesn't name), `moved` (its Claude shows another session)
/// or `unreachable`.
pub fn stop(id: &str, stop: Stop) -> Result<()> {
    let files = Files::of(id)?;
    let recorded = files.record.exists();
    let answer = connect(&files).map(|mut stream| {
        stream.set_read_timeout(Some(Duration::from_secs(10)))?;
        protocol::write(&mut stream, &Message::Stop(stop))?;
        protocol::read(&mut stream)
    });
    match answer {
        Some(Ok(Some(Message::Stopped))) => println!("stopped"),
        Some(Ok(Some(Message::NotStopped(reason)))) => println!("{reason}"),
        // A keeper that stops takes its record and its socket away first.
        _ if !recorded => println!("gone"),
        _ if keeper_runs(&files.lock) => println!("unreachable"),
        _ => {
            remove_if_there(&files.record)?;
            remove_if_there(&files.lock)?;
            println!("gone");
        }
    }
    Ok(())
}

/// Whether a keeper holds the lock at `path`.
pub fn keeper_runs(path: &Path) -> bool {
    let Ok(file) = File::open(path) else {
        return false;
    };
    // SAFETY: flock on a descriptor this process owns; the lock goes with it.
    unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) != 0 }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_size_goes_at_once_and_a_later_one_once_it_stayed() {
        let unknown = Size::default();
        let first = Size {
            columns: 52,
            lines: 48,
            width: 0,
            height: 0,
        };
        let dragged = Size {
            columns: 60,
            ..first
        };
        assert!(!size_goes(unknown, true, unknown));
        assert!(size_goes(first, false, unknown));
        assert!(!size_goes(first, true, first));
        assert!(!size_goes(dragged, false, first));
        assert!(size_goes(dragged, true, first));
        // A tab that goes behind others keeps the size it has.
        assert!(!size_goes(unknown, true, first));
    }

    #[test]
    fn a_keeper_that_does_not_answer_a_hello_counts_as_gone() {
        let options = |session: &str| Options {
            id: "claude-test".into(),
            install: String::new(),
            process: String::new(),
            tab: "tab".into(),
            new: false,
            take: false,
            again: false,
            scrollback: None,
            pass_exit: true,
            kind: Kind::ClaudePlain,
            title: None,
            program: Vec::new(),
            session: session.into(),
        };
        let session = "0b4f9c1e-2d7a-4e7b-9c3a-6f1d2e3a4b5c";
        // The keeper took the connection and says nothing.
        let (tab, mut keeper) = UnixStream::pair().unwrap();
        let began = Instant::now();
        let greeted = greet_within(tab, &options(session), Duration::from_millis(200))
            .unwrap()
            .unwrap();
        assert!(matches!(greeted.first, Some(Err(_))));
        let waited = began.elapsed();
        assert!(
            waited >= Duration::from_millis(200) && waited < Duration::from_secs(3),
            "waited {waited:?}"
        );
        assert!(matches!(
            protocol::read(&mut keeper).unwrap(),
            Some(Message::Hello(hello)) if hello.session == session
        ));
        // One that answers in time: the wait is over for what follows.
        let (tab, mut keeper) = UnixStream::pair().unwrap();
        protocol::write(&mut keeper, &Message::Showing).unwrap();
        let greeted = greet_within(tab, &options(session), Duration::from_millis(200))
            .unwrap()
            .unwrap();
        assert!(matches!(greeted.first, Some(Ok(Some(Message::Showing)))));
        assert_eq!(greeted.reader.read_timeout().unwrap(), None);
        // One that shows another session by now, and one that ended: each
        // says so and closes, after which macOS refuses to change the
        // socket's wait.
        let answers = |answer: Message| {
            let (tab, mut keeper) = UnixStream::pair().unwrap();
            let keeper = std::thread::spawn(move || {
                assert!(matches!(protocol::read(&mut keeper).unwrap(), Some(Message::Hello(_))));
                protocol::write(&mut keeper, &answer).unwrap();
            });
            let greeted = greet_within(tab, &options(session), Duration::from_secs(5)).unwrap();
            keeper.join().unwrap();
            greeted
        };
        assert!(answers(Message::Moved).is_none());
        let ended = answers(Message::Exit(0)).unwrap();
        assert!(matches!(ended.first, Some(Ok(Some(Message::Exit(0))))));
        // A tab that names no session doesn't wait for an answer.
        let (tab, _keeper) = UnixStream::pair().unwrap();
        let greeted = greet_within(tab, &options(""), Duration::from_millis(200))
            .unwrap()
            .unwrap();
        assert!(greeted.first.is_none());
    }

    #[test]
    fn enter_is_told_from_answers_and_pastes() {
        let found =
            |bytes: &[u8]| KeyFinder::default().feed(bytes, &[Key::Enter]).is_some();
        assert!(found(b"\r"));
        assert!(found(b"abc\r"));
        assert!(!found(b"\x1b[12;40R"));
        assert!(!found(b"\x1b]11;rgb:0000/0000/0000\x1b\\"));
        assert!(!found(b"\x1b[200~line one\rline two\r\x1b[201~"));
        assert!(found(b"\x1b[200~pasted\x1b[201~\r"));
        assert!(!found(b"\x1b[I\x1b[O"));
        let mut split = KeyFinder::default();
        let enter = &[Key::Enter];
        assert_eq!(split.feed(b"\x1b[200~a\r", enter), None);
        assert_eq!(split.feed(b"b\r\x1b[2", enter), None);
        assert_eq!(split.feed(b"01~", enter), None);
        assert_eq!(split.feed(b"\r", enter), Some((Key::Enter, 0)));
    }

    #[test]
    fn ctrl_z_is_told_from_answers_and_pastes() {
        let suspend = &[Key::Suspend];
        let found = |bytes: &[u8]| KeyFinder::default().feed(bytes, suspend);
        // The byte Zed's terminal sends, and where it begins: what was
        // typed before it still goes to Claude.
        assert_eq!(found(b"\x1a"), Some((Key::Suspend, 0)));
        assert_eq!(found(b"abc\x1a"), Some((Key::Suspend, 3)));
        // The kitty keyboard protocol's and xterm's modifyOtherKeys'.
        assert_eq!(found(b"ab\x1b[122;5u"), Some((Key::Suspend, 2)));
        assert_eq!(found(b"\x1b[27;5;122~"), Some((Key::Suspend, 0)));
        // Other keys, and an Enter before it, aren't it.
        assert_eq!(found(b"\x1b[122;2u"), None);
        assert_eq!(found(b"\x1b[27;5;121~"), None);
        assert_eq!(found(b"z\r\x03"), None);
        assert_eq!(found(b"\r\x1a"), Some((Key::Suspend, 1)));
        // Inside a paste, and inside an answer to a query, it is text.
        assert_eq!(found(b"\x1b[200~a\x1ab\x1b[122;5u\x1b[201~"), None);
        assert_eq!(found(b"\x1b[200~a\x1b[201~\x1a"), Some((Key::Suspend, 13)));
        assert_eq!(found(b"\x1bP1$r\x1a\x1b\\"), None);
        assert_eq!(found(b"\x1b]11;rgb:1a1a/1a1a/1a1a\x07"), None);
        // A sequence that began in an earlier read begins before these bytes.
        let mut split = KeyFinder::default();
        assert_eq!(split.feed(b"ab\x1b[122", suspend), None);
        assert_eq!(split.feed(b";5u", suspend), Some((Key::Suspend, 0)));
        // A watching tab's Enter comes first when both are looked for.
        let both = &[Key::Enter, Key::Suspend];
        assert_eq!(KeyFinder::default().feed(b"\r\x1a", both), Some((Key::Enter, 0)));
        assert_eq!(KeyFinder::default().feed(b"\x1a\r", both), Some((Key::Suspend, 0)));
    }
}
