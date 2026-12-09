//! The socket behind `zed claude <command>`. Scripts, tests and Claude
//! sessions drive the sidebar with the code its rows, buttons and message
//! boxes run, see "The command line" in DESIGN.md.

use super::*;
use clap::{Parser, Subcommand};
use futures::{AsyncBufReadExt as _, AsyncWriteExt as _, io::BufReader};
use gpui::{AnyWindowHandle, AsyncApp};
use serde_json::json;
use smol::net::unix::{UnixListener, UnixStream};
use std::os::unix::fs::PermissionsExt as _;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

/// The socket in Zed's data folder that `zed claude` connects to. The `cli`
/// crate names it too.
pub const SOCKET_NAME: &str = "claude-control.sock";

const EXIT_FAILED: i32 = 1;
const EXIT_USAGE: i32 = 2;
const EXIT_NOT_FOUND: i32 = 3;
// 4, Zed isn't running, is the client's.
const EXIT_TIMEOUT: i32 = 5;

const POLL: Duration = Duration::from_millis(100);
const OPEN_TIMEOUT: Duration = Duration::from_secs(60);
/// A new session's tab links once Claude named its job, see
/// `JOB_TITLE_WAIT`.
const START_TIMEOUT: Duration = Duration::from_secs(90);
/// How long a new tab Zed doesn't draw may keep its session from being
/// listed before the command gives up on it (see [`undrawn_note`]).
const UNDRAWN_TIMEOUT: Duration = Duration::from_secs(15);
const STOP_TIMEOUT: Duration = Duration::from_secs(30);
const EVENTS_EVERY: Duration = Duration::from_millis(250);
const TURN_SETTLED: Duration = Duration::from_millis(1500);

type Failure = (i32, String);

#[derive(Parser)]
#[command(
    name = "zed claude",
    about = "Drive the Claude sidebar of a running Zed. `zed claude help` prints the guide.",
    disable_help_subcommand = true
)]
struct ControlArgs {
    #[command(subcommand)]
    command: ControlCommand,
}

#[derive(Subcommand)]
enum ControlCommand {
    /// List the sessions the sidebar knows, with their state and tab.
    Ls {
        #[arg(long)]
        json: bool,
    },
    /// The rows the sidebar of the front window draws, in order.
    Rows {
        #[arg(long)]
        json: bool,
    },
    /// Open the session's tab, or bring it to the front, as a click on its row.
    Open { session: String },
    /// Start a session in a project, as its "+" button, and print its id.
    New {
        /// `<host>:<folder>`, or a folder on this machine.
        project: String,
        /// The agent: "claude" (the "+" button), "pi" (its π button) or
        /// "terminal" (the >_ button, a shell).
        #[arg(long, default_value = "claude")]
        agent: String,
        /// A first message, sent once the tab shows Claude.
        #[arg(long)]
        prompt: Option<String>,
    },
    /// Send a message through the session tab's box, as Enter in the box. A
    /// terminal has no box: the text goes into it as typed, with Enter.
    Send {
        session: String,
        text: String,
        /// Wait until Claude's turn for it ended.
        #[arg(long)]
        wait: bool,
        /// Seconds `--wait` waits at most.
        #[arg(long, default_value_t = 600)]
        timeout: u64,
    },
    /// Press a key in the session tab's terminal: enter, escape, tab,
    /// shift+tab, backspace, space, up, down, left, right, ctrl+<letter> or
    /// one character.
    Key { session: String, key: String },
    /// Print the session tab's screen, what its box holds and its note.
    Capture {
        session: String,
        #[arg(long)]
        json: bool,
        /// Every row, the scrollback's included, not only the screen.
        #[arg(long)]
        all: bool,
    },
    /// Wait until the session gets to a state.
    Wait {
        session: String,
        /// idle, working, needs-you, reconnecting, connected, closed, or
        /// text=<text> on its tab's screen.
        #[arg(long)]
        until: String,
        /// Seconds to wait at most.
        #[arg(long, default_value_t = 60)]
        timeout: u64,
    },
    /// Stop the session, as its Stop button.
    Stop { session: String },
    /// Fork the session, as its Fork button, and print the fork's id.
    Fork { session: String },
    /// Close the session's tab, as closing the tab.
    Close { session: String },
    /// Print each change of a session's state or tab until interrupted.
    Events {
        #[arg(long)]
        json: bool,
    },
    /// Print the guide.
    Help,
}

const GUIDE: &str = r#"zed claude: drive the Claude sidebar of a running Zed

Every command acts as the sidebar's own button, row or message box does, in
the Zed whose data folder holds the socket (`--user-data-dir DIR` right after
`claude` picks another one).

  zed claude ls [--json]                  sessions, their state and tab
  zed claude rows [--json]                the rows the front window's sidebar draws
  zed claude open <session>               a click on the session's row
  zed claude new <host>:<folder> [--prompt TEXT]
                                          the project's "+"; prints the new id
  zed claude send <session> TEXT [--wait] [--timeout S]
                                          a message from the box; --wait waits for the turn
  zed claude key <session> KEY            a key in the tab's terminal
  zed claude capture <session> [--json]   the tab's screen, box text and note
  zed claude wait <session> --until idle|working|needs-you|reconnecting|connected|closed|text=TEXT
                                          [--timeout S]
  zed claude stop|fork|close <session>    Stop, Fork, or closing the tab
  zed claude events [--json]              changes of state and tabs, until stopped

A session is its id, or 4 or more characters from its start, as `ls` shows.
A folder on this machine needs no host: `zed claude new ~/code/app`.

States: working, needs-permission, needs-input, idle, stopped, and
disconnected while Zed isn't connected to the session's host. "needs-you" in
`wait` also counts a turn that ended asking you something or with an error
you haven't looked at.

Exit codes: 0 done, 1 failed, 2 bad command line, 3 no such session or more
than one matches, 4 Zed isn't running, 5 timed out.

A window behind another draws nothing, and a new tab gets its size only
once drawn. Where `zed-term` keeps the session, the session starts all the
same; elsewhere the attach script waits for the size, and `new` and `fork`
give up after 15 s on a tab that stays undrawn, and say so. In a folder Claude Code doesn't trust yet,
the tab asks whether to trust it. Either way the command says what the tab
shows when it times out.

From another machine, run it over ssh on the Mac that runs Zed, such as
`ssh macbook /Applications/Zed.app/Contents/MacOS/cli claude ls`.
Commands other than ls, rows, capture, wait and events change what Zed shows,
in front of whoever uses that Mac.
"#;

/// Listens on the socket in Zed's data folder.
#[cfg(not(test))]
pub(super) fn start(cx: &mut App) {
    let path = paths::data_dir().join(SOCKET_NAME);
    match listen(&path, cx) {
        Ok(()) => log::info!("claude control socket at {path:?}"),
        Err(error) => log::error!("claude control socket {path:?}: {error:#}"),
    }
}

fn listen(path: &Path, cx: &mut App) -> Result<()> {
    let listener = bind(path)?;
    cx.spawn(async move |cx| {
        loop {
            match listener.accept().await {
                Ok((stream, _)) => cx.spawn(async move |cx| serve(stream, cx).await).detach(),
                Err(error) => {
                    log::error!("claude control socket stopped: {error}");
                    break;
                }
            }
        }
    })
    .detach();
    Ok(())
}

fn bind(path: &Path) -> Result<UnixListener> {
    if std::os::unix::net::UnixStream::connect(path).is_ok() {
        anyhow::bail!("another Zed with this data folder answers on it");
    }
    match std::fs::remove_file(path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error).context("removing the socket a Zed before left"),
    }
    let listener = UnixListener::bind(path)?;
    // Only you drive your Zed. A new socket gives others no write access,
    // which connecting needs, so it isn't open before this either.
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    Ok(listener)
}

#[derive(Deserialize)]
struct Request {
    argv: Vec<String>,
}

async fn serve(stream: UnixStream, cx: &mut AsyncApp) {
    let mut request = String::new();
    if let Err(error) = BufReader::new(stream.clone())
        .read_line(&mut request)
        .await
    {
        log::warn!("claude control: reading a request: {error}");
        return;
    }
    let gone = Arc::new(AtomicBool::new(false));
    // The client sends nothing more, so a read that ends means it went away,
    // and a command that waits can stop.
    cx.background_spawn({
        let mut stream = stream.clone();
        let gone = gone.clone();
        async move {
            let mut buffer = [0u8; 64];
            while let Ok(read) = futures::AsyncReadExt::read(&mut stream, &mut buffer).await {
                if read == 0 {
                    break;
                }
            }
            gone.store(true, Ordering::SeqCst);
        }
    })
    .detach();
    let mut output = Output {
        sink: Sink::Stream(stream),
        gone,
    };
    let code = match serde_json::from_str::<Request>(&request) {
        Ok(request) => run(request.argv, &mut output, cx).await,
        Err(error) => {
            output.err(format!("bad request: {error}")).await;
            EXIT_USAGE
        }
    };
    output.write("exit", json!(code)).await;
}

/// Where a command's lines go: the client, or a test.
struct Output {
    sink: Sink,
    gone: Arc<AtomicBool>,
}

enum Sink {
    Stream(UnixStream),
    #[cfg(test)]
    Lines {
        out: Vec<String>,
        err: Vec<String>,
    },
}

impl Output {
    async fn write(&mut self, key: &str, value: serde_json::Value) {
        match &mut self.sink {
            Sink::Stream(stream) => {
                let mut line = serde_json::Map::new();
                line.insert(key.to_string(), value);
                let line = format!("{}\n", serde_json::Value::Object(line));
                if stream.write_all(line.as_bytes()).await.is_err() {
                    self.gone.store(true, Ordering::SeqCst);
                }
            }
            #[cfg(test)]
            Sink::Lines { out, err } => {
                let text = value.as_str().map(str::to_string).unwrap_or_default();
                match key {
                    "out" => out.push(text),
                    "err" => err.push(text),
                    _ => {}
                }
            }
        }
    }

    async fn out(&mut self, text: impl Into<String>) {
        self.write("out", json!(text.into())).await
    }

    async fn err(&mut self, text: impl Into<String>) {
        self.write("err", json!(text.into())).await
    }

    fn gone(&self) -> bool {
        self.gone.load(Ordering::SeqCst)
    }
}

/// Runs one `zed claude` command, with a line in the usage record when it
/// comes and one when it ends.
async fn run(argv: Vec<String>, output: &mut Output, cx: &mut AsyncApp) -> i32 {
    crate::usage::action("command", crate::usage::Via::Command, json!({"argv": argv}));
    let started = std::time::Instant::now();
    let words = argv.clone();
    let code = run_args(argv, output, cx).await;
    crate::usage::event(
        "command-done",
        json!({"argv": words, "code": code, "ms": started.elapsed().as_millis() as u64}),
    );
    code
}

async fn run_args(argv: Vec<String>, output: &mut Output, cx: &mut AsyncApp) -> i32 {
    let args = match ControlArgs::try_parse_from(std::iter::once("zed claude".to_string()).chain(argv))
    {
        Ok(args) => args,
        Err(error) => {
            let text = error.render().to_string();
            return match error.kind() {
                clap::error::ErrorKind::DisplayHelp | clap::error::ErrorKind::DisplayVersion => {
                    output.out(text).await;
                    0
                }
                _ => {
                    output.err(text).await;
                    EXIT_USAGE
                }
            };
        }
    };
    match command(args.command, output, cx).await {
        Ok(()) => 0,
        Err((code, message)) => {
            output.err(message).await;
            code
        }
    }
}

async fn command(
    command: ControlCommand,
    output: &mut Output,
    cx: &mut AsyncApp,
) -> std::result::Result<(), Failure> {
    crate::remote::note_command();
    match command {
        ControlCommand::Help => {
            output.out(GUIDE.trim_end()).await;
            Ok(())
        }
        ControlCommand::Ls { json } => {
            let listed = cx.update(|cx| list_sessions(json, cx));
            output.out(listed).await;
            Ok(())
        }
        ControlCommand::Rows { json } => {
            let rows = cx.update(|cx| list_rows(json, cx))?;
            output.out(rows).await;
            Ok(())
        }
        ControlCommand::Open { session } => {
            let target = cx.update(|cx| find(&session, cx))?;
            let id = target.session.id.clone();
            // A click on its row only says so too, see `open_session`.
            if cx.update(|cx| target.place.sidebar.read(cx).store.read(cx).is_stopping(&id)) {
                return Err((
                    EXIT_FAILED,
                    format!("{} is still stopping: try again in a moment", short(&id)),
                ));
            }
            let asked = Instant::now();
            target.update(cx, |sidebar, window, cx| {
                sidebar.open_session(target.session.clone(), window, cx)
            })?;
            let place = target.place.clone();
            let opened = poll(OPEN_TIMEOUT, output, cx, |cx| {
                tab(&place.sidebar, &id, cx).is_some_and(|tab| tab.front(cx))
            })
            .await;
            if !opened {
                let said = cx.update(|cx| said_since(&place, asked, cx));
                return Err((
                    EXIT_TIMEOUT,
                    format!("{} didn't show in a tab within {OPEN_TIMEOUT:?}{said}", short(&id)),
                ));
            }
            output.out(format!("opened {id}")).await;
            Ok(())
        }
        ControlCommand::New {
            project,
            agent,
            prompt,
        } => {
            let agent = claude_sessions::Agent::from_name(&agent).ok_or_else(|| {
                (
                    EXIT_USAGE,
                    format!(
                        "there is no agent {agent:?}; they are {}",
                        claude_sessions::Agent::ALL
                            .map(|agent| agent.label().to_lowercase())
                            .join(", ")
                    ),
                )
            })?;
            let (host, cwd) = parse_project(&project);
            let place = cx
                .update(|cx| places(cx).into_iter().next())
                .ok_or_else(no_window)?;
            let id = start_and_link(&place, output, cx, move |sidebar, window, cx| {
                sidebar.start_new_session(agent, cwd, host, window, cx)
            })
            .await?;
            // An agent whose new session the sidebar names links its tab before
            // the agent runs; the id is good for the other commands once the
            // session is listed.
            let waiting = Instant::now();
            let mut undrawn = String::new();
            let listed = poll(START_TIMEOUT, output, cx, |cx| {
                if find(&id, cx).is_ok() {
                    return true;
                }
                undrawn = tab(&place.sidebar, &id, cx)
                    .map(|tab| undrawn_note(&tab.terminal, cx))
                    .unwrap_or_default();
                !undrawn.is_empty() && waiting.elapsed() >= UNDRAWN_TIMEOUT
            })
            .await;
            if !listed || cx.update(|cx| find(&id, cx).is_err()) {
                return Err((
                    EXIT_TIMEOUT,
                    format!(
                        "{} started in a tab but isn't listed within {} s{undrawn}",
                        short(&id),
                        waiting.elapsed().as_secs()
                    ),
                ));
            }
            if let Some(prompt) = prompt {
                send_through_box(&place, &id, &prompt, cx)?;
            }
            output.out(id).await;
            Ok(())
        }
        ControlCommand::Fork { session } => {
            let target = cx.update(|cx| find(&session, cx))?;
            let original = target.session.clone();
            let id = start_and_link(&target.place, output, cx, move |sidebar, window, cx| {
                sidebar.fork_session(original, window, cx)
            })
            .await?;
            output.out(id).await;
            Ok(())
        }
        ControlCommand::Send {
            session,
            text,
            wait,
            timeout,
        } => {
            let target = cx.update(|cx| find(&session, cx))?;
            let id = target.session.id.clone();
            let place = target.place.clone();
            if !target.session.agent.has_box() {
                let tab = cx
                    .update(|cx| tab(&place.sidebar, &id, cx))
                    .ok_or_else(|| no_tab(&id))?;
                let mut typed = text.into_bytes();
                typed.push(b'\r');
                cx.update(|cx| tab.terminal.update(cx, |terminal, _| terminal.input(typed)));
                output.out("sent").await;
                return Ok(());
            }
            send_through_box(&place, &id, &text, cx)?;
            if wait {
                let timeout = Duration::from_secs(timeout);
                // The box reads Claude's work off the screen, at once also
                // over SSH, where the session's status comes seconds later.
                let mut saw_working = false;
                let mut idle_since = None;
                let done = poll(timeout, output, cx, |cx| {
                    let Some((sending, working)) = tab(&place.sidebar, &id, cx)
                        .and_then(|tab| tab.input(cx))
                        .map(|input| input.read(cx).sending_and_working(cx))
                    else {
                        return false;
                    };
                    let now = cx.background_executor().now();
                    turn_is_over(&mut saw_working, &mut idle_since, sending, working, now)
                })
                .await;
                if !done {
                    return Err((
                        EXIT_TIMEOUT,
                        format!("{}'s turn didn't end within {timeout:?}", short(&id)),
                    ));
                }
            }
            output.out("sent").await;
            Ok(())
        }
        ControlCommand::Key { session, key } => {
            let bytes = key_bytes(&key)
                .ok_or_else(|| (EXIT_USAGE, format!("unknown key {key:?}, see `zed claude key --help`")))?;
            let target = cx.update(|cx| find(&session, cx))?;
            let tab = cx
                .update(|cx| tab(&target.place.sidebar, &target.session.id, cx))
                .ok_or_else(|| no_tab(&target.session.id))?;
            cx.update(|cx| tab.terminal.update(cx, |terminal, _| terminal.input(bytes)));
            output.out("pressed").await;
            Ok(())
        }
        ControlCommand::Capture { session, json, all } => {
            let target = cx.update(|cx| find(&session, cx))?;
            let id = target.session.id.clone();
            let tab = cx
                .update(|cx| tab(&target.place.sidebar, &id, cx))
                .ok_or_else(|| no_tab(&id))?;
            let captured = cx
                .update_window(target.place.window, |_, window, cx| {
                    capture(&id, &tab, json, all, window, cx)
                })
                .map_err(failed)?;
            output.out(captured).await;
            Ok(())
        }
        ControlCommand::Wait {
            session,
            until,
            timeout,
        } => {
            let condition = Condition::parse(&until).ok_or_else(|| {
                (
                    EXIT_USAGE,
                    format!("unknown condition {until:?}, see `zed claude wait --help`"),
                )
            })?;
            let target = cx.update(|cx| find(&session, cx))?;
            let id = target.session.id.clone();
            let place = target.place.clone();
            let timeout = Duration::from_secs(timeout);
            let met = poll(timeout, output, cx, |cx| condition.holds(&place, &id, cx)).await;
            if !met {
                let now = cx.update(|cx| describe(&place, &id, cx));
                return Err((
                    EXIT_TIMEOUT,
                    format!("{} isn't {until} after {timeout:?}: {now}", short(&id)),
                ));
            }
            output.out(until).await;
            Ok(())
        }
        ControlCommand::Stop { session } => {
            let target = cx.update(|cx| find(&session, cx))?;
            let id = target.session.id.clone();
            let place = target.place.clone();
            if cx.update(|cx| place.sidebar.read(cx).store.read(cx).live(&id).is_none()) {
                return Err((EXIT_FAILED, format!("{} isn't running", short(&id))));
            }
            target.update(cx, |sidebar, window, cx| {
                sidebar.close_session(id.clone(), window, cx)
            })?;
            // The session counts as not running from the stop on, and its
            // stop runs behind that: "stopped" is said once it is over.
            let stopped = poll(STOP_TIMEOUT, output, cx, |cx| {
                let store = place.sidebar.read(cx).store.read(cx);
                store.live(&id).is_none() && !store.is_stopping(&id)
            })
            .await;
            if !stopped {
                return Err((
                    EXIT_TIMEOUT,
                    format!("{} still runs after {STOP_TIMEOUT:?}", short(&id)),
                ));
            }
            output.out("stopped").await;
            Ok(())
        }
        ControlCommand::Close { session } => {
            let target = cx.update(|cx| find(&session, cx))?;
            let id = target.session.id.clone();
            let place = target.place.clone();
            let tab = cx
                .update(|cx| tab(&place.sidebar, &id, cx))
                .ok_or_else(|| no_tab(&id))?;
            let item = cx
                .update(|cx| tab.pane.read(cx).item_for_index(tab.ix).map(|item| item.item_id()))
                .ok_or_else(|| no_tab(&id))?;
            let closing = cx
                .update_window(place.window, |_, window, cx| {
                    tab.pane.update(cx, |pane, cx| {
                        pane.close_item_by_id(item, SaveIntent::Skip, window, cx)
                    })
                })
                .map_err(failed)?;
            closing.await.map_err(failed)?;
            let closed = poll(STOP_TIMEOUT, output, cx, |cx| tab_by_terminal(&tab, cx).is_none()).await;
            if !closed {
                return Err((EXIT_TIMEOUT, format!("{}'s tab didn't close", short(&id))));
            }
            output.out("closed").await;
            Ok(())
        }
        ControlCommand::Events { json } => {
            let mut last = cx.update(snapshot);
            while !output.gone() {
                cx.background_executor().timer(EVENTS_EVERY).await;
                let now = cx.update(snapshot);
                for line in changes(&last, &now, json) {
                    output.out(line).await;
                }
                last = now;
            }
            Ok(())
        }
    }
}

/// A sidebar and its window.
#[derive(Clone)]
struct Place {
    window: AnyWindowHandle,
    sidebar: Entity<ClaudeSidebar>,
}

/// The sidebars and their windows, the front window's first.
fn places(cx: &mut App) -> Vec<Place> {
    let sidebars: Vec<Entity<ClaudeSidebar>> = cx
        .try_global::<GlobalSharedState>()
        .map(|shared| shared.0.read(cx).sidebars.clone())
        .unwrap_or_default()
        .iter()
        .filter_map(WeakEntity::upgrade)
        .collect();
    let windows = cx.windows();
    let mut places: Vec<Place> = sidebars
        .into_iter()
        .filter_map(|sidebar| {
            let multi_workspace = sidebar.read(cx).multi_workspace.upgrade()?.entity_id();
            let window = windows.iter().copied().find(|window| {
                cx.update_window(*window, |root, _, _| root.entity_id() == multi_workspace)
                    .unwrap_or(false)
            })?;
            Some(Place { window, sidebar })
        })
        .collect();
    let active = cx.active_window();
    if let Some(front) = places.iter().position(|place| Some(place.window) == active) {
        let place = places.remove(front);
        places.insert(0, place);
    }
    places
}

struct Target {
    place: Place,
    session: ClaudeSession,
}

impl Target {
    fn update(
        &self,
        cx: &mut AsyncApp,
        update: impl FnOnce(&mut ClaudeSidebar, &mut Window, &mut Context<ClaudeSidebar>),
    ) -> std::result::Result<(), Failure> {
        let sidebar = self.place.sidebar.clone();
        cx.update_window(self.place.window, |_, window, cx| {
            sidebar.update(cx, |sidebar, cx| update(sidebar, window, cx))
        })
        .map_err(failed)
    }
}

/// The session `query` names: its id, or 4 or more characters from its
/// start. The window showing its tab acts on it, else the front one.
fn find(query: &str, cx: &mut App) -> std::result::Result<Target, Failure> {
    let places = places(cx);
    let mut found: Vec<ClaudeSession> = Vec::new();
    for place in &places {
        for session in all_sessions(place.sidebar.read(cx), cx) {
            let matches =
                session.id == query || (query.len() >= 4 && session.id.starts_with(query));
            if matches && !found.iter().any(|known| known.id == session.id) {
                found.push(session);
            }
        }
    }
    if let Some(exact) = found.iter().find(|session| session.id == query) {
        found = vec![exact.clone()];
    }
    let session = match found.len() {
        0 => {
            return Err((
                EXIT_NOT_FOUND,
                format!("no session matches {query:?}; `zed claude ls` lists them"),
            ));
        }
        1 => found.remove(0),
        _ => {
            let names: Vec<String> = found
                .iter()
                .map(|session| format!("  {} {}", session.id, title(session)))
                .collect();
            return Err((
                EXIT_NOT_FOUND,
                format!("{query:?} matches more than one session:\n{}", names.join("\n")),
            ));
        }
    };
    let place = places
        .iter()
        .find(|place| tab(&place.sidebar, &session.id, cx).is_some())
        .or(places.first())
        .cloned()
        .ok_or_else(no_window)?;
    Ok(Target { place, session })
}

/// A session's tab: its terminal and where it is.
struct Tab {
    terminal: Entity<Terminal>,
    pane: Entity<Pane>,
    ix: usize,
    workspace: Entity<Workspace>,
}

impl Tab {
    fn front(&self, cx: &App) -> bool {
        self.pane.read(cx).active_item_index() == self.ix
    }

    fn input(&self, cx: &App) -> Option<Entity<ClaudeInput>> {
        tab_input(&self.pane, self.ix, cx)
    }
}

/// The tab of the sidebar's window that shows `session_id`.
fn tab(sidebar: &Entity<ClaudeSidebar>, session_id: &str, cx: &App) -> Option<Tab> {
    let sidebar = sidebar.read(cx);
    let terminal = sidebar.session_terminals.get(session_id)?.upgrade()?;
    let multi_workspace = sidebar.multi_workspace.upgrade()?;
    let workspaces: Vec<Entity<Workspace>> =
        multi_workspace.read(cx).workspaces().cloned().collect();
    workspaces.into_iter().find_map(|workspace| {
        let (pane, ix) =
            find_terminal_tab(&workspace, cx, |tab| tab.entity_id() == terminal.entity_id())?;
        Some(Tab {
            terminal: terminal.clone(),
            pane,
            ix,
            workspace,
        })
    })
}

/// The tab of `tab`'s terminal, wherever it is now.
fn tab_by_terminal(tab: &Tab, cx: &App) -> Option<(Entity<Pane>, usize)> {
    let id = tab.terminal.entity_id();
    find_terminal_tab(&tab.workspace, cx, |terminal| terminal.entity_id() == id)
}

pub(crate) fn state(sidebar: &ClaudeSidebar, session: &ClaudeSession, cx: &App) -> &'static str {
    if session
        .host
        .as_ref()
        .is_some_and(|host| !sidebar.host_connected(host, cx))
    {
        return "disconnected";
    }
    let store = sidebar.store.read(cx);
    // Its row says "Stopping…": its stop takes long.
    if store.shows_stopping(&session.id) {
        return "stopping";
    }
    match store.live(&session.id).map(|live| live.status) {
        None => "stopped",
        Some(LiveStatus::Working) => "working",
        Some(LiveStatus::NeedsPermission) => "needs-permission",
        Some(LiveStatus::NeedsInput) => "needs-input",
        Some(LiveStatus::Idle) => "idle",
    }
}

/// How a turn that ended while you looked elsewhere left the session.
fn mark(sidebar: &ClaudeSidebar, session_id: &str, cx: &App) -> Option<&'static str> {
    let mark = sidebar.shared.read(cx).unseen.get(session_id)?;
    Some(match mark.kind {
        MarkKind::Finished => "finished",
        MarkKind::WaitingForReply => "waiting-for-reply",
        MarkKind::Failed => "failed",
    })
}

fn title(session: &ClaudeSession) -> &str {
    if session.title.is_empty() {
        "New session"
    } else {
        &session.title
    }
}

/// The sessions in the order the list shows them, then those it doesn't
/// show, such as hidden ones.
fn all_sessions(sidebar: &ClaudeSidebar, cx: &App) -> Vec<ClaudeSession> {
    let mut sessions = sidebar.ordered_sessions.clone();
    for session in sidebar.store.read(cx).sessions() {
        if !sessions.iter().any(|known| known.id == session.id) {
            sessions.push(session.clone());
        }
    }
    sessions
}

fn session(sidebar: &ClaudeSidebar, id: &str, cx: &App) -> Option<ClaudeSession> {
    sidebar
        .ordered_sessions
        .iter()
        .chain(sidebar.store.read(cx).sessions())
        .find(|session| session.id == id)
        .cloned()
}

fn short(id: &str) -> &str {
    id.get(..8).unwrap_or(id)
}

/// What the sidebar showed in a toast or on a row since `since`, as the end
/// of a message.
fn said_since(place: &Place, since: Instant, cx: &App) -> String {
    match &*place.sidebar.read(cx).last_message.borrow() {
        Some((at, message)) if *at >= since => format!("; the sidebar said: {message}"),
        _ => String::new(),
    }
}

fn no_window() -> Failure {
    (EXIT_FAILED, "no Zed window has a Claude sidebar".into())
}

fn no_tab(id: &str) -> Failure {
    (
        EXIT_FAILED,
        format!("{0} has no tab; `zed claude open {0}` opens one", short(id)),
    )
}

fn failed(error: anyhow::Error) -> Failure {
    (EXIT_FAILED, format!("{error:#}"))
}

/// Checks `done` every `POLL` until it holds, `timeout` passed or the client
/// went away; tells whether it held.
/// Whether the turn after a message is over, for `send --wait`, which
/// asks with every poll: the box holds no message (`sending`) and Claude,
/// which worked since the message went (`saw_working`), doesn't
/// (`working`), as the box reads it. A turn as short as a poll may show no
/// work at all, so one without any for `TURN_SETTLED`, counted in
/// `idle_since`, is over too.
/// On 2026-11-18 the box read Claude as idle in the middle of a turn, in a
/// tab too narrow for Claude's footer (`input_box::footer_row_is_whole`):
/// 5 of 5 sends of a message whose turn took 2.2 s came back after 0.2 to
/// 0.8 s, and for a day every send waited for `TURN_SETTLED` without work.
fn turn_is_over(
    saw_working: &mut bool,
    idle_since: &mut Option<Instant>,
    sending: bool,
    working: bool,
    now: Instant,
) -> bool {
    if sending || working {
        // Work while the message waits in the box is the turn before.
        *saw_working = !sending;
        *idle_since = None;
        return false;
    }
    *saw_working || now.saturating_duration_since(*idle_since.get_or_insert(now)) >= TURN_SETTLED
}

async fn poll(
    timeout: Duration,
    output: &Output,
    cx: &mut AsyncApp,
    mut done: impl FnMut(&mut App) -> bool,
) -> bool {
    let started = cx.background_executor().now();
    loop {
        if cx.update(|cx| done(cx)) {
            return true;
        }
        if output.gone()
            || cx.background_executor().now().saturating_duration_since(started) >= timeout
        {
            return false;
        }
        cx.background_executor().timer(POLL).await;
    }
}

/// `<host>:<folder>`, or a folder on this machine, which starts with `/` or
/// `~`.
fn parse_project(project: &str) -> (Option<String>, PathBuf) {
    let local = |path: &str| PathBuf::from(shellexpand_home(path));
    if project.starts_with('/') || project.starts_with('~') {
        return (None, local(project));
    }
    match project.split_once(':') {
        Some((host, folder)) if !host.is_empty() => (Some(host.to_string()), PathBuf::from(folder)),
        _ => (None, local(project)),
    }
}

fn shellexpand_home(path: &str) -> String {
    match path.strip_prefix('~') {
        Some(rest) => format!("{}{rest}", paths::home_dir().display()),
        None => path.to_string(),
    }
}

/// The sessions linked to a tab of the sidebar's window.
fn linked(sidebar: &Entity<ClaudeSidebar>, cx: &App) -> HashSet<String> {
    sidebar
        .read(cx)
        .session_terminals
        .keys()
        .filter(|id| tab(sidebar, id, cx).is_some())
        .cloned()
        .collect()
}

/// The terminal tabs of the sidebar's window.
fn terminals(sidebar: &Entity<ClaudeSidebar>, cx: &App) -> Vec<Entity<Terminal>> {
    let Some(multi_workspace) = sidebar.read(cx).multi_workspace.upgrade() else {
        return Vec::new();
    };
    let workspaces: Vec<Entity<Workspace>> =
        multi_workspace.read(cx).workspaces().cloned().collect();
    workspaces
        .iter()
        .flat_map(|workspace| terminals_in(workspace, cx))
        .collect()
}

/// Runs `start`, which opens a tab for a new session, and returns the id of
/// the session that tab links to.
async fn start_and_link(
    place: &Place,
    output: &Output,
    cx: &mut AsyncApp,
    start: impl FnOnce(&mut ClaudeSidebar, &mut Window, &mut Context<ClaudeSidebar>),
) -> std::result::Result<String, Failure> {
    let before = cx.update(|cx| linked(&place.sidebar, cx));
    let tabs_before = cx.update(|cx| terminals(&place.sidebar, cx));
    let asked = Instant::now();
    let sidebar = place.sidebar.clone();
    cx.update_window(place.window, |_, window, cx| {
        sidebar.update(cx, |sidebar, cx| start(sidebar, window, cx))
    })
    .map_err(failed)?;
    let mut new_id = None;
    poll(START_TIMEOUT, output, cx, |cx| {
        new_id = linked(&place.sidebar, cx).difference(&before).next().cloned();
        new_id.is_some()
            || (asked.elapsed() >= UNDRAWN_TIMEOUT
                && terminals(&place.sidebar, cx).iter().any(|terminal| {
                    !tabs_before
                        .iter()
                        .any(|before| before.entity_id() == terminal.entity_id())
                        && !undrawn_note(terminal, cx).is_empty()
                }))
    })
    .await;
    if let Some(id) = new_id {
        return Ok(id);
    }
    // What a new tab shows tells why, such as Claude asking whether to trust
    // the folder, or the attach script waiting for a taller terminal.
    let (said, shown) = cx.update(|cx| {
        let shown: Vec<String> = terminals(&place.sidebar, cx)
            .into_iter()
            .filter(|terminal| {
                !tabs_before
                    .iter()
                    .any(|before| before.entity_id() == terminal.entity_id())
            })
            .flat_map(|terminal| {
                let rows = screen(terminal.read(cx), false);
                let start = rows.len().saturating_sub(3);
                rows.into_iter().skip(start).collect::<Vec<_>>()
            })
            .filter(|row| !row.trim().is_empty())
            .collect();
        (said_since(place, asked, cx), shown)
    });
    let shown = if shown.is_empty() {
        String::new()
    } else {
        format!("; its tab shows: {}", shown.join(" | "))
    };
    let undrawn = cx.update(|cx| {
        terminals(&place.sidebar, cx)
            .into_iter()
            .filter(|terminal| {
                !tabs_before
                    .iter()
                    .any(|before| before.entity_id() == terminal.entity_id())
            })
            .map(|terminal| undrawn_note(&terminal, cx))
            .find(|note| !note.is_empty())
            .unwrap_or_default()
    });
    Err((
        EXIT_TIMEOUT,
        format!(
            "no new session showed in a tab within {} s{said}{shown}{undrawn}",
            asked.elapsed().as_secs()
        ),
    ))
}

/// Why a new tab may get nowhere while Zed hasn't drawn it: without
/// `zed-term` the attach scripts wait for its size, which comes once its
/// window draws. Empty for a tab Zed drew.
fn undrawn_note(terminal: &Entity<Terminal>, cx: &App) -> String {
    if terminal.read(cx).drawn_size().is_some() {
        return String::new();
    }
    "; Zed hasn't drawn its tab yet: its window is covered, minimized or off screen, \
     or the screen is locked or asleep"
        .to_string()
}

fn send_through_box(
    place: &Place,
    id: &str,
    text: &str,
    cx: &mut AsyncApp,
) -> std::result::Result<(), Failure> {
    let input = cx
        .update(|cx| tab(&place.sidebar, id, cx).and_then(|tab| tab.input(cx)))
        .ok_or_else(|| no_tab(id))?;
    cx.update_window(place.window, |_, window, cx| {
        input.update(cx, |input, cx| input.send_text(text, window, cx))
    })
    .map_err(failed)?
    .map_err(failed)
}

/// What a key sends to the terminal.
fn key_bytes(key: &str) -> Option<Vec<u8>> {
    let named: &[u8] = match key.to_ascii_lowercase().as_str() {
        "enter" | "return" => b"\r",
        "escape" | "esc" => b"\x1b",
        "tab" => b"\t",
        "shift+tab" => b"\x1b[Z",
        "backspace" => b"\x7f",
        "space" => b" ",
        "up" => b"\x1b[A",
        "down" => b"\x1b[B",
        "right" => b"\x1b[C",
        "left" => b"\x1b[D",
        lower => {
            if let Some(letter) = lower.strip_prefix("ctrl+")
                && let [byte] = letter.as_bytes()
                && byte.is_ascii_lowercase()
            {
                return Some(vec![byte & 0x1f]);
            }
            let mut chars = key.chars();
            let (Some(single), None) = (chars.next(), chars.next()) else {
                return None;
            };
            return Some(single.to_string().into_bytes());
        }
    };
    Some(named.to_vec())
}

/// The rows of the screen, or with `all` of the scrollback too.
fn screen(terminal: &Terminal, all: bool) -> Vec<String> {
    let rows = if all {
        terminal.all_rows()
    } else {
        terminal.screen_bottom_rows(terminal.viewport_lines())
    };
    let mut rows: Vec<String> = rows
        .into_iter()
        .map(|row| row.trim_end().to_string())
        .collect();
    while rows.last().is_some_and(|row| row.is_empty()) {
        rows.pop();
    }
    rows
}

fn capture(id: &str, tab: &Tab, json: bool, all: bool, window: &Window, cx: &App) -> String {
    let terminal = tab.terminal.read(cx);
    let rows = screen(terminal, all);
    let reconnecting = terminal.waits_to_respawn();
    let input = tab.input(cx);
    let box_text = input.as_ref().map(|input| input.read(cx).text(cx));
    let note = input
        .as_ref()
        .and_then(|input| input.read(cx).note_text(window, cx));
    if json {
        return json!({
            "id": id,
            "title": terminal.title(false),
            "rows": rows,
            "box": box_text,
            "note": note,
            "reconnecting": reconnecting,
            "front": tab.front(cx),
        })
        .to_string();
    }
    let mut lines = rows;
    if let Some(box_text) = box_text {
        lines.push(format!("[box] {box_text}"));
    }
    if let Some(note) = note {
        lines.push(format!("[note] {note}"));
    }
    if reconnecting {
        lines.push("[reconnecting]".into());
    }
    lines.join("\n")
}

enum Condition {
    Idle,
    Working,
    NeedsYou,
    Reconnecting,
    Connected,
    Closed,
    Text(String),
}

impl Condition {
    fn parse(until: &str) -> Option<Self> {
        Some(match until {
            "idle" => Self::Idle,
            "working" => Self::Working,
            "needs-you" => Self::NeedsYou,
            "reconnecting" => Self::Reconnecting,
            "connected" => Self::Connected,
            "closed" => Self::Closed,
            _ => Self::Text(until.strip_prefix("text=")?.to_string()),
        })
    }

    fn holds(&self, place: &Place, id: &str, cx: &App) -> bool {
        let sidebar = place.sidebar.read(cx);
        let session = session(sidebar, id, cx);
        let session = session.as_ref();
        let tab = tab(&place.sidebar, id, cx);
        match self {
            Self::Idle => session.is_some_and(|session| state(sidebar, session, cx) == "idle"),
            Self::Working => {
                session.is_some_and(|session| state(sidebar, session, cx) == "working")
            }
            Self::NeedsYou => {
                session.is_some_and(|session| sidebar.badge(session, cx).needs_you())
            }
            Self::Reconnecting => tab.is_some_and(|tab| tab.terminal.read(cx).waits_to_respawn()),
            Self::Connected => {
                tab.is_some_and(|tab| !tab.terminal.read(cx).waits_to_respawn())
                    && session.is_some_and(|session| state(sidebar, session, cx) != "disconnected")
            }
            Self::Closed => tab.is_none(),
            Self::Text(text) => {
                tab.is_some_and(|tab| screen(tab.terminal.read(cx), false).iter().any(|row| row.contains(text.as_str())))
            }
        }
    }
}

/// The session's state and tab, for a message after a wait timed out.
fn describe(place: &Place, id: &str, cx: &App) -> String {
    let sidebar = place.sidebar.read(cx);
    let state = session(sidebar, id, cx).map_or("unknown", |session| state(sidebar, &session, cx));
    let tab = match tab(&place.sidebar, id, cx) {
        None => "no tab",
        Some(tab) if tab.terminal.read(cx).waits_to_respawn() => "its tab is reconnecting",
        Some(_) => "it has a tab",
    };
    format!("{state}, {tab}")
}

/// Every session the sidebars list, each once, with the window of its tab.
fn sessions_with_tabs(cx: &mut App) -> Vec<(ClaudeSession, Place, Option<(usize, Tab)>)> {
    let places = places(cx);
    let mut listed: Vec<(ClaudeSession, Place, Option<(usize, Tab)>)> = Vec::new();
    for place in &places {
        for session in all_sessions(place.sidebar.read(cx), cx) {
            if listed.iter().any(|(known, _, _)| known.id == session.id) {
                continue;
            }
            let shown = places.iter().enumerate().find_map(|(ix, place)| {
                tab(&place.sidebar, &session.id, cx).map(|tab| (ix + 1, place.clone(), tab))
            });
            match shown {
                Some((window, place, tab)) => listed.push((session, place, Some((window, tab)))),
                None => listed.push((session, place.clone(), None)),
            }
        }
    }
    listed
}

fn list_sessions(json: bool, cx: &mut App) -> String {
    let listed = sessions_with_tabs(cx);
    if json {
        let sessions: Vec<serde_json::Value> = listed
            .iter()
            .map(|(session, place, tab)| {
                let sidebar = place.sidebar.read(cx);
                json!({
                    "id": session.id,
                    "agent": session.agent.label().to_lowercase(),
                    "title": title(session),
                    "host": session.host,
                    "cwd": session.cwd,
                    "state": state(sidebar, session, cx),
                    "mark": mark(sidebar, &session.id, cx),
                    "needs_you": sidebar.badge(session, cx).needs_you(),
                    "turns": session.stats.turns,
                    "tab": tab.as_ref().map(|(window, tab)| json!({
                        "window": window,
                        "front": tab.front(cx),
                        "reconnecting": tab.terminal.read(cx).waits_to_respawn(),
                    })),
                })
            })
            .collect();
        return json!({ "sessions": sessions }).to_string();
    }
    let mut lines = Vec::new();
    let mut folder: Option<(Option<String>, PathBuf)> = None;
    for (session, place, tab) in &listed {
        let here = (session.host.clone(), session.cwd.clone());
        if folder.as_ref() != Some(&here) {
            lines.push(format!(
                "{} {}",
                session.host.as_deref().unwrap_or("this machine"),
                session.cwd.display()
            ));
            folder = Some(here);
        }
        let sidebar = place.sidebar.read(cx);
        let mut line = format!(
            "  {}  {:<16} {}",
            short(&session.id),
            state(sidebar, session, cx),
            title(session)
        );
        if let Some(mark) = mark(sidebar, &session.id, cx) {
            line.push_str(&format!("  [{mark}]"));
        }
        if let Some((window, tab)) = tab {
            line.push_str(&format!("  (tab in window {window}"));
            if tab.front(cx) {
                line.push_str(", in front");
            }
            if tab.terminal.read(cx).waits_to_respawn() {
                line.push_str(", reconnecting");
            }
            line.push(')');
        }
        lines.push(line);
    }
    if lines.is_empty() {
        "no sessions".into()
    } else {
        lines.join("\n")
    }
}

fn list_rows(json: bool, cx: &mut App) -> std::result::Result<String, Failure> {
    let place = places(cx).into_iter().next().ok_or_else(no_window)?;
    let sidebar = place.sidebar.read(cx);
    let rows: Vec<(serde_json::Value, String)> = sidebar
        .entries
        .iter()
        .map(|entry| match entry {
            Entry::Machine {
                host,
                label,
                folded,
                projects,
                waiting,
                working,
                ..
            } => (
                json!({
                    "kind": "machine", "host": host, "label": label.as_ref(),
                    "folded": folded, "projects": projects, "waiting": waiting,
                    "working": working,
                }),
                if *folded {
                    format!("{label} (folded, {projects} projects)")
                } else {
                    format!("{label}")
                },
            ),
            Entry::Project {
                cwd,
                name,
                host,
                sessions,
                waiting,
                collapsed,
                connected,
                ..
            } => (
                json!({
                    "kind": "project", "cwd": cwd, "name": name.as_ref(), "host": host,
                    "sessions": sessions, "waiting": waiting, "collapsed": collapsed,
                    "connected": connected,
                }),
                format!(
                    "  {name}{}{}",
                    if *collapsed { " (collapsed)" } else { "" },
                    if *waiting > 0 { format!(", {waiting} need you") } else { String::new() }
                ),
            ),
            Entry::Session { session, depth } => {
                let badge = sidebar.badge(session, cx);
                let pinned = sidebar
                    .shared
                    .read(cx)
                    .marks
                    .pinned_sessions
                    .contains(&session.id);
                (
                    json!({
                        "kind": "session", "id": session.id, "title": title(session),
                        "agent": session.agent.label().to_lowercase(),
                        "depth": depth, "badge": format!("{badge:?}"), "pinned": pinned,
                    }),
                    format!(
                        "    {}{} {badge:?} {}",
                        "  ".repeat(*depth),
                        short(&session.id),
                        title(session)
                    ),
                )
            }
            Entry::ShowMore { cwd, hidden } => (
                json!({ "kind": "show-more", "cwd": cwd, "hidden": hidden }),
                format!("    show {hidden} more"),
            ),
            Entry::ShowLess { cwd } => (
                json!({ "kind": "show-less", "cwd": cwd }),
                "    show less".into(),
            ),
            Entry::OlderProjects {
                host,
                count,
                expanded,
            } => (
                json!({ "kind": "older-projects", "host": host, "count": count, "expanded": expanded }),
                format!("  older projects ({count}){}", if *expanded { ", open" } else { "" }),
            ),
        })
        .collect();
    Ok(if json {
        serde_json::Value::Array(rows.into_iter().map(|(row, _)| row).collect()).to_string()
    } else {
        rows.into_iter()
            .map(|(_, line)| line)
            .collect::<Vec<_>>()
            .join("\n")
    })
}

/// A session's tab: whether it reconnects now, and how often its connection
/// dropped.
type TabSnapshot = Option<(bool, usize)>;

/// Each session's state and its tab.
fn snapshot(cx: &mut App) -> Vec<(String, &'static str, TabSnapshot)> {
    sessions_with_tabs(cx)
        .into_iter()
        .map(|(session, place, tab)| {
            let state = state(place.sidebar.read(cx), &session, cx);
            let tab = tab.map(|(_, tab)| {
                let terminal = tab.terminal.read(cx);
                (terminal.waits_to_respawn(), terminal.respawn_drops())
            });
            (session.id, state, tab)
        })
        .collect()
}

fn changes(
    last: &[(String, &'static str, TabSnapshot)],
    now: &[(String, &'static str, TabSnapshot)],
    json: bool,
) -> Vec<String> {
    let mut lines = Vec::new();
    for (id, state, tab) in now {
        let before = last.iter().find(|(known, _, _)| known == id);
        if before.is_none_or(|(_, before, _)| before != state) {
            lines.push(if json {
                json!({ "type": "state", "id": id, "state": state }).to_string()
            } else {
                format!("{} {state}", short(id))
            });
        }
        let tab_before = before.and_then(|(_, _, tab)| *tab);
        let events = match (tab_before, *tab) {
            (None, None) => Vec::new(),
            (Some(_), None) => vec!["tab-closed"],
            (None, Some((true, _))) => vec!["tab-reconnecting"],
            (None, Some((false, _))) => vec!["tab-opened"],
            (Some((was_waiting, drops_before)), Some((waiting, drops))) => {
                // A tab can drop and connect again between two looks (a
                // reconnect takes about 0.3 s); only its count of drops
                // tells then.
                let drops = drops
                    .saturating_sub(drops_before)
                    .max(usize::from(waiting && !was_waiting));
                let mut events = Vec::new();
                if was_waiting && (!waiting || drops > 0) {
                    events.push("tab-connected");
                }
                for _ in 0..drops {
                    events.extend(["tab-reconnecting", "tab-connected"]);
                }
                if waiting && drops > 0 {
                    events.pop();
                }
                events
            }
        };
        for event in events {
            lines.push(if json {
                json!({ "type": "tab", "id": id, "event": event }).to_string()
            } else {
                format!("{} {event}", short(id))
            });
        }
    }
    for (id, _, _) in last {
        if !now.iter().any(|(known, _, _)| known == id) {
            lines.push(if json {
                json!({ "type": "gone", "id": id }).to_string()
            } else {
                format!("{} gone", short(id))
            });
        }
    }
    lines
}

#[cfg(test)]
pub(super) mod test_support {
    use super::*;

    /// Runs `zed claude <argv>` against the sidebars of the test's windows
    /// and returns its exit code, its output and its errors.
    pub(crate) fn run_command(
        argv: &[&str],
        cx: &mut gpui::VisualTestContext,
    ) -> (i32, Vec<String>, Vec<String>) {
        let argv: Vec<String> = argv.iter().map(|arg| arg.to_string()).collect();
        let result = Rc::new(RefCell::new(None));
        cx.spawn({
            let argv = argv.clone();
            let result = result.clone();
            async move |mut cx| {
                let mut output = Output {
                    sink: Sink::Lines {
                        out: Vec::new(),
                        err: Vec::new(),
                    },
                    gone: Arc::new(AtomicBool::new(false)),
                };
                let code = run(argv, &mut output, &mut cx).await;
                if let Sink::Lines { out, err } = output.sink {
                    *result.borrow_mut() = Some((code, out, err));
                }
            }
        })
        .detach();
        // The command polls on GPUI's timers, which move only as the test
        // advances the clock.
        for _ in 0..2400 {
            cx.executor().advance_clock(POLL);
            cx.run_until_parked();
            if let Some(result) = result.borrow_mut().take() {
                return result;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("zed claude {argv:?} didn't finish");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::TestAppContext;
    use std::io::{BufRead as _, Write as _};

    #[test]
    fn keys_become_what_a_terminal_sends() {
        assert_eq!(key_bytes("enter"), Some(b"\r".to_vec()));
        assert_eq!(key_bytes("Escape"), Some(b"\x1b".to_vec()));
        assert_eq!(key_bytes("shift+tab"), Some(b"\x1b[Z".to_vec()));
        assert_eq!(key_bytes("up"), Some(b"\x1b[A".to_vec()));
        assert_eq!(key_bytes("ctrl+c"), Some(vec![3]));
        assert_eq!(key_bytes("1"), Some(b"1".to_vec()));
        assert_eq!(key_bytes("é"), Some("é".as_bytes().to_vec()));
        assert_eq!(key_bytes("ctrl+"), None);
        assert_eq!(key_bytes("f13"), None);
    }

    #[test]
    fn a_turn_is_over_once_claude_worked_and_no_longer_does() {
        let start = Instant::now();
        let at = |millis: u64| start + Duration::from_millis(millis);
        let (mut saw_working, mut idle_since) = (false, None);
        let mut over = |sending: bool, working: bool, millis: u64| {
            turn_is_over(&mut saw_working, &mut idle_since, sending, working, at(millis))
        };
        // The message waits in the box while Claude works on the turn
        // before, goes, and Claude shows no work yet.
        assert!(!over(true, true, 0));
        assert!(!over(false, false, 100));
        assert!(!over(false, true, 200));
        assert!(!over(false, true, 2200));
        // The answer came: the command returns with the next poll.
        assert!(over(false, false, 2300));

        // A turn too short to show any work.
        let (mut saw_working, mut idle_since) = (false, None);
        let mut over = |millis: u64| {
            turn_is_over(&mut saw_working, &mut idle_since, false, false, at(millis))
        };
        assert!(!over(0));
        assert!(!over(1400));
        assert!(over(1500));
    }

    #[test]
    fn a_project_names_its_host_unless_it_is_a_path_here() {
        assert_eq!(
            parse_project("devbox:/home/u/app"),
            (Some("devbox".into()), PathBuf::from("/home/u/app"))
        );
        assert_eq!(
            parse_project("win:C:\\Users\\me"),
            (Some("win".into()), PathBuf::from("C:\\Users\\me"))
        );
        assert_eq!(parse_project("/tmp/x"), (None, PathBuf::from("/tmp/x")));
        assert_eq!(
            parse_project("~/code"),
            (None, paths::home_dir().join("code"))
        );
    }

    #[test]
    fn events_tell_what_changed() {
        let last = vec![
            ("a".to_string(), "idle", Some((false, 0))),
            ("b".to_string(), "working", None),
            ("c".to_string(), "idle", Some((false, 0))),
        ];
        let now = vec![
            ("a".to_string(), "working", Some((true, 1))),
            ("b".to_string(), "working", Some((false, 0))),
            ("d".to_string(), "idle", None),
        ];
        assert_eq!(
            changes(&last, &now, false),
            ["a working", "a tab-reconnecting", "b tab-opened", "d idle", "c gone"]
        );
        assert_eq!(changes(&now, &now, false), Vec::<String>::new());
        let back = vec![("a".to_string(), "working", Some((false, 1)))];
        assert_eq!(changes(&now[..1], &back, false), ["a tab-connected"]);
    }

    /// A drop shorter than the time between two looks still shows.
    #[test]
    fn events_tell_a_drop_between_two_looks() {
        let tab = |waiting, drops| vec![("a".to_string(), "idle", Some((waiting, drops)))];
        assert_eq!(
            changes(&tab(false, 0), &tab(false, 1), false),
            ["a tab-reconnecting", "a tab-connected"]
        );
        assert_eq!(
            changes(&tab(true, 1), &tab(true, 2), false),
            ["a tab-connected", "a tab-reconnecting"]
        );
        assert_eq!(
            changes(&tab(true, 1), &tab(false, 2), false),
            ["a tab-connected", "a tab-reconnecting", "a tab-connected"]
        );
    }

    /// A client gets each line of a command's output and its exit code.
    #[gpui::test]
    async fn the_socket_answers_a_command(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(SOCKET_NAME);
        cx.update(|cx| listen(&path, cx)).unwrap();
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let client = std::thread::spawn({
            let path = path.clone();
            move || {
                let mut stream = std::os::unix::net::UnixStream::connect(&path).unwrap();
                writeln!(stream, r#"{{"argv": ["help"]}}"#).unwrap();
                std::io::BufReader::new(stream)
                    .lines()
                    .map(|line| serde_json::from_str::<serde_json::Value>(&line.unwrap()).unwrap())
                    .take_while(|line| line.get("exit").is_none())
                    .count()
            }
        });
        for _ in 0..400 {
            cx.run_until_parked();
            if client.is_finished() {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(client.join().unwrap(), 1, "one line of output before the exit code");
        assert!(
            bind(&path).is_err(),
            "a second Zed with the same data folder doesn't take the socket"
        );
    }
}
