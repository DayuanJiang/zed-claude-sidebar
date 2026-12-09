//! `zed-term`: keeps the shells of the Zed sidebar's terminals on an SSH
//! host while no tab shows them, and shows them in tabs, with the terminal
//! emulator Zed itself runs (alacritty).
//!
//! * `zed-term keep <id> <folder> <columns> <lines> <width> <height>
//!   [<scrollback lines>] [--kind terminal|claude|pi|claude-plain]
//!   [--title <title>] [--expire <seconds>] [--session <session id>
//!   --launcher <path> [--seen <Unix seconds>]] [-- <program> <args>...]`
//!   runs the shell of
//!   terminal `id`, or the program, see `keeper`. For `claude-plain` the
//!   program is the launcher with what follows `--`: `new <session id>`,
//!   `fork <new session id> <source session id>` or `resume <session id>
//!   [--continue] [--saved-env] [--fork-of <source session id>]`.
//! * `zed-term attach <id> --install <id> --process <id> --tab <id> [--new]
//!   [--take] [--again] [--scrollback <lines>] [--pass-exit] [--kind ...]
//!   [--title ...] [--session <session id>] [-- <program> <args>...]` shows
//!   it in the tab it runs in, starting it with `--new`, see `attach`.
//! * `zed-term stop <id> [--session <session id>] [--idle] [--tabs
//!   <tab>,<tab>...] [--only-for <install>]` ends it, when what it is given
//!   holds.
//! * `zed-term claude new|fork|open|again|back|reopen <session id> --install
//!   <id> --process <id> --tab <id> --launcher <path> [--take] [--scrollback
//!   <lines>] [--from <source session id>] [--title <title>]` shows a plain
//!   Claude session in the tab it runs in, through the keeper that runs it
//!   or one it starts; `zed-term claude ahead <session id> --launcher <path>
//!   --size <columns> <lines> <width> <height> --expire <seconds>
//!   [--scrollback <lines>] [--title <title>]` starts a new session before
//!   the click that opens it; and `zed-term claude-recover` starts those
//!   again that went down with the host, see `claude`.
//! * `zed-term turn prompt|stop|fail`, the hooks of a plain Claude, note how
//!   its turns stand for the sidebar, see `turn`.
//! * `zed-term search <text> <folder>...` searches the Claude Code
//!   transcripts of the folders for the sidebar, and `zed-term index
//!   [--idle] <folder>...` reads them ahead of a search, see `search`.
//! * `zed-term version`.

mod attach;
mod claude;
mod files;
mod keeper;
mod protocol;
mod search;
mod snapshot;
mod status;
mod turn;

/// What a kept program is, for what a tab that watches it says.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Kind {
    /// A shell the sidebar started with ">_".
    #[default]
    Terminal,
    /// `claude attach <job>`.
    Claude,
    /// pi.
    Pi,
    /// Claude Code itself, started through the sidebar's launcher, see
    /// `claude.rs`.
    ClaudePlain,
}

impl Kind {
    fn parse(text: &str) -> Result<Kind> {
        match text {
            "terminal" => Ok(Kind::Terminal),
            "claude" => Ok(Kind::Claude),
            "pi" => Ok(Kind::Pi),
            "claude-plain" => Ok(Kind::ClaudePlain),
            other => anyhow::bail!("no kind {other:?}"),
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Kind::Terminal => "terminal",
            Kind::Claude => "claude",
            Kind::Pi => "pi",
            Kind::ClaudePlain => "claude-plain",
        }
    }

    /// The title of a tab that watches, which the sidebar tells it by.
    pub fn watching_title(self) -> &'static str {
        match self {
            Kind::Terminal => "terminal (watching)",
            Kind::Claude | Kind::ClaudePlain => "claude (watching)",
            Kind::Pi => "pi (watching)",
        }
    }

    /// The title of a tab that shows a note in place of the session.
    pub fn message_title(self) -> &'static str {
        match self {
            Kind::Terminal => "terminal (message)",
            Kind::Claude | Kind::ClaudePlain => "claude (message)",
            Kind::Pi => "pi (message)",
        }
    }

    /// The line under the screen of a tab that watches, as `attach.sh`
    /// says it without zed-term. The tab that shows the session is most
    /// often one of Zed on another Mac, which "Another Zed tab opened this
    /// session" (until 2026-11-18) had you look for in this window.
    pub fn watching_note(self) -> &'static str {
        "Shown in another tab or on another Mac. Press Enter to show it here."
    }
}

/// Puts a terminal back as a shell expects it, after a program that ended
/// without doing so: no half sequence, the main screen, no mouse, focus or
/// paste reports, the kitty keyboard protocol's keys as before, the cursor
/// shown.
pub const RESET_SCREEN: &str = "\x18\x1b[?2026l\x1b[?1049l\x1b[r\x1b[?6l\x1b[4l\x1b[?7h\x1b(B\x0f\
     \x1b[0m\x1b]8;;\x1b\\\x1b[0 q\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1005l\x1b[?1006l\
     \x1b[?1015l\x1b[?1004l\x1b[?2004l\x1b[<u\x1b[?1l\x1b>\x1b[?25h";

/// The program `keep` and `attach --new` run after `--`, and the flags
/// before it.
struct Launch {
    kind: Kind,
    title: Option<String>,
    program: Vec<String>,
}

/// Takes `--kind`, `--title` and `-- <program>...` from `args`, leaving the
/// rest.
fn launch_options(args: &[&str]) -> Result<(Launch, Vec<String>)> {
    let mut launch = Launch {
        kind: Kind::Terminal,
        title: None,
        program: Vec::new(),
    };
    let mut rest = Vec::new();
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        match *arg {
            "--kind" => launch.kind = Kind::parse(args.next().context("--kind takes a kind")?)?,
            "--title" => {
                launch.title = Some(args.next().context("--title takes a title")?.to_string())
            }
            "--" => {
                launch.program = args.map(|arg| arg.to_string()).collect();
                break;
            }
            other => rest.push(other.to_string()),
        }
    }
    Ok((launch, rest))
}

use anyhow::{Context as _, Result};
use protocol::Size;

/// Writes a line to the keeper's log, its stderr. A full disk drops the
/// line: there's nowhere else to say so, and `eprintln!` would panic and take
/// the shell with it.
pub fn log(message: impl std::fmt::Display) {
    use std::io::Write as _;
    let seconds = std::time::SystemTime::now()
        .duration_since(std::time::SystemTime::UNIX_EPOCH)
        .map_or(0, |since| since.as_secs());
    let line = format!("{seconds} {}: {message}\n", std::process::id());
    std::io::stderr().write_all(line.as_bytes()).ok();
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    // Claude Code's hooks: they end with 0 and print nothing whatever
    // happens, see `turn`.
    if let ["turn", rest @ ..] = args.iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
        return turn::hook(rest.first().copied().unwrap_or_default());
    }
    if let Err(error) = run(args) {
        eprintln!("zed-term: {error:#}");
        std::process::exit(2);
    }
}

fn run(args: Vec<String>) -> Result<()> {
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match args.as_slice() {
        ["version"] => {
            println!(
                "zed-term {} protocol {}",
                env!("CARGO_PKG_VERSION"),
                protocol::VERSION
            );
            Ok(())
        }
        ["keep", id, folder, columns, lines, width, height, rest @ ..] => {
            let number = |text: &str| text.parse::<u16>().context("a size");
            let (launch, rest) = launch_options(rest)?;
            let mut scrollback = None;
            let mut session = String::new();
            let mut launcher = None;
            let mut expire = None;
            let mut seen = 0;
            let mut rest = rest.iter();
            while let Some(argument) = rest.next() {
                let mut value = || {
                    rest.next()
                        .with_context(|| format!("{argument} takes a value"))
                };
                match argument.as_str() {
                    "--session" => session = value()?.clone(),
                    "--launcher" => launcher = Some(value()?.into()),
                    "--expire" => {
                        let seconds = value()?.parse().context("--expire")?;
                        expire = Some(std::time::Duration::from_secs(seconds));
                    }
                    "--seen" => seen = value()?.parse().context("--seen")?,
                    lines if scrollback.is_none() => {
                        scrollback = Some(lines.parse().context("the scrollback")?)
                    }
                    _ => anyhow::bail!("keep takes one scrollback size"),
                }
            }
            keeper::run(keeper::Options {
                id: id.to_string(),
                folder: folder.into(),
                size: Size {
                    columns: number(columns)?,
                    lines: number(lines)?,
                    width: number(width)?,
                    height: number(height)?,
                },
                scrollback: scrollback.unwrap_or(keeper::SCROLLBACK),
                kind: launch.kind,
                title: launch.title,
                program: launch.program,
                session,
                launcher,
                expire,
                seen,
            })
        }
        ["attach", id, rest @ ..] => {
            let (launch, rest) = launch_options(rest)?;
            let mut options = attach::Options {
                id: id.to_string(),
                install: String::new(),
                process: String::new(),
                tab: String::new(),
                new: false,
                take: false,
                again: false,
                scrollback: None,
                pass_exit: false,
                kind: launch.kind,
                title: launch.title,
                program: launch.program,
                session: String::new(),
            };
            let mut rest = rest.iter();
            while let Some(flag) = rest.next() {
                let mut value = || {
                    rest.next()
                        .map(|value| value.to_string())
                        .with_context(|| format!("{flag} takes a value"))
                };
                match flag.as_str() {
                    "--install" => options.install = value()?,
                    "--process" => options.process = value()?,
                    "--tab" => options.tab = value()?,
                    "--session" => options.session = value()?,
                    "--new" => options.new = true,
                    "--take" => options.take = true,
                    "--again" => options.again = true,
                    "--pass-exit" => options.pass_exit = true,
                    "--scrollback" => {
                        options.scrollback = Some(value()?.parse().context("--scrollback")?)
                    }
                    other => anyhow::bail!("attach doesn't take {other}"),
                }
            }
            attach::run(options)
        }
        ["stop", id, rest @ ..] => {
            let mut stop = protocol::Stop::default();
            let mut rest = rest.iter();
            while let Some(flag) = rest.next() {
                let mut value = || {
                    rest.next()
                        .map(|value| value.to_string())
                        .with_context(|| format!("{flag} takes a value"))
                };
                match *flag {
                    "--only-for" => stop.only_for = Some(value()?),
                    "--session" => stop.session = value()?,
                    "--idle" => stop.idle = true,
                    "--tabs" => {
                        stop.tabs = Some(
                            value()?
                                .split(',')
                                .filter(|tab| !tab.is_empty())
                                .map(str::to_string)
                                .collect(),
                        )
                    }
                    other => anyhow::bail!("stop doesn't take {other}"),
                }
            }
            attach::stop(id, stop)
        }
        ["claude", "ahead", session, rest @ ..] => {
            let (launch, rest) = launch_options(rest)?;
            anyhow::ensure!(launch.program.is_empty(), "claude takes no program");
            let mut launcher = None;
            let mut size = None;
            let mut expire = None;
            let mut scrollback = None;
            let mut rest = rest.iter();
            while let Some(flag) = rest.next() {
                let mut value = || {
                    rest.next()
                        .with_context(|| format!("{flag} takes a value"))
                };
                match flag.as_str() {
                    "--launcher" => launcher = Some(std::path::PathBuf::from(value()?)),
                    "--size" => {
                        let mut number = || value()?.parse::<u16>().context("a size");
                        size = Some(Size {
                            columns: number()?,
                            lines: number()?,
                            width: number()?,
                            height: number()?,
                        });
                    }
                    "--expire" => expire = Some(value()?.parse().context("--expire")?),
                    "--scrollback" => {
                        scrollback = Some(value()?.parse().context("--scrollback")?)
                    }
                    other => anyhow::bail!("claude ahead doesn't take {other}"),
                }
            }
            claude::ahead(claude::Ahead {
                session: session.to_string(),
                launcher: launcher.context("claude ahead takes --launcher <path>")?,
                size: size.context("claude ahead takes --size")?,
                expire: expire.context("claude ahead takes --expire <seconds>")?,
                scrollback,
                title: launch.title,
            })
        }
        ["claude", mode, session, rest @ ..] => {
            let (launch, rest) = launch_options(rest)?;
            anyhow::ensure!(launch.program.is_empty(), "claude takes no program");
            let mut options = claude::Options {
                mode: claude::Mode::parse(mode)?,
                session: session.to_string(),
                install: String::new(),
                process: String::new(),
                tab: String::new(),
                launcher: Default::default(),
                take: false,
                scrollback: None,
                from: None,
                title: launch.title,
            };
            let mut rest = rest.iter();
            while let Some(flag) = rest.next() {
                let mut value = || {
                    rest.next()
                        .map(|value| value.to_string())
                        .with_context(|| format!("{flag} takes a value"))
                };
                match flag.as_str() {
                    "--install" => options.install = value()?,
                    "--process" => options.process = value()?,
                    "--tab" => options.tab = value()?,
                    "--launcher" => options.launcher = value()?.into(),
                    "--from" => options.from = Some(value()?),
                    "--take" => options.take = true,
                    "--scrollback" => {
                        options.scrollback = Some(value()?.parse().context("--scrollback")?)
                    }
                    other => anyhow::bail!("claude doesn't take {other}"),
                }
            }
            anyhow::ensure!(
                !options.launcher.as_os_str().is_empty(),
                "claude takes --launcher <path>"
            );
            claude::open(options)
        }
        ["claude-recover"] => claude::recover(),
        ["search", query, folders @ ..] => search::run(Some(query), folders, false),
        ["index", "--idle", folders @ ..] => search::run(None, folders, true),
        ["index", folders @ ..] => search::run(None, folders, false),
        _ => anyhow::bail!(
            "usage: zed-term version | keep <id> <folder> <columns> <lines> <width> <height> | \
             attach <id> --install <id> --process <id> --tab <id> [--new] [--take] [--again] \
             [--scrollback <lines>] [--pass-exit] [--kind <kind>] [--title <title>] \
             [--session <session id>] [-- <program>...] | \
             stop <id> [--session <session id>] [--idle] [--tabs <tab>,<tab>...] \
             [--only-for <install>] | \
             claude new|fork|open|again|back|reopen <session id> --install <id> --process <id> \
             --tab <id> --launcher <path> [--take] [--scrollback <lines>] \
             [--from <source session id>] [--title <title>] | \
             claude ahead <session id> --launcher <path> --size <columns> <lines> <width> <height> \
             --expire <seconds> [--scrollback <lines>] [--title <title>] | claude-recover | \
             turn prompt|stop|fail | \
             search <text> <folder>... | index [--idle] <folder>..."
        ),
    }
}
