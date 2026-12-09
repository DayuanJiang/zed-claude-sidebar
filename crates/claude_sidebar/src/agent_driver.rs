//! What differs between the coding agents on the driving side: how their
//! tabs are told apart, how they are started, stopped and counted. Shared
//! code calls these functions; this file and `agent.rs` in the sessions
//! crate are the only places that match on the agent.

use crate::{pi_driver, remote, terminal_driver};
use anyhow::Result;
use claude_sessions::Agent;
use collections::HashMap;
use gpui::{App, AsyncApp, Entity, EntityId, Global, WeakEntity};
use std::time::Instant;
use terminal::Terminal;
use workspace::Workspace;

/// Whether the tab `terminal` shows its session now.
pub(crate) fn tab_shows_session(agent: Agent, terminal: &Terminal) -> bool {
    match agent {
        Agent::Claude => crate::shows_attached_session(terminal),
        Agent::Pi => pi_driver::tab_shows_session(terminal),
        Agent::Terminal => terminal_driver::tab_shows_session(terminal),
    }
}

/// Whether the tab only watches its session while another tab shows it,
/// as `attach.sh` does without tmux and `zed-term` does.
pub(crate) fn tab_watches(agent: Agent, terminal: &Terminal) -> bool {
    match agent {
        Agent::Claude => crate::watches_session(terminal),
        Agent::Terminal => terminal_driver::tab_watches(terminal),
        Agent::Pi => pi_driver::tab_watches(terminal),
    }
}

/// Whether the tab watches its session while another tab shows it,
/// whatever the session's agent.
pub(crate) fn tab_watches_any(terminal: &Terminal) -> bool {
    [Agent::Claude, Agent::Terminal, Agent::Pi]
        .into_iter()
        .any(|agent| tab_watches(agent, terminal))
}

/// When each tab that watched last got the Enter that takes its session
/// back, from the sidebar or from its box.
#[derive(Default)]
struct TakeBacks(HashMap<EntityId, Instant>);

impl Global for TakeBacks {}

/// Enter in a tab that watches takes its session back. A tab that got one
/// less than `TAKE_BACK_SETTLES` ago, from the sidebar or from its box, is
/// taking it already and gets none: false. A second Enter would reach the
/// session, and answer what it asks then.
pub(crate) fn send_take_back(terminal: &Entity<Terminal>, cx: &mut App) -> bool {
    let id = terminal.entity_id();
    let now = cx.background_executor().now();
    let sent = &mut cx.default_global::<TakeBacks>().0;
    sent.retain(|_, at| now.saturating_duration_since(*at) < crate::TAKE_BACK_SETTLES);
    if sent.contains_key(&id) {
        return false;
    }
    sent.insert(id, now);
    terminal.update(cx, |terminal, _| terminal.input(b"\r".to_vec()));
    true
}

/// An Enter you typed into the terminal of a tab that watches takes its
/// session back too: [`send_take_back`] sends no second one after it.
pub(crate) fn note_take_back(terminal: &Entity<Terminal>, cx: &mut App) {
    let now = cx.background_executor().now();
    cx.default_global::<TakeBacks>()
        .0
        .insert(terminal.entity_id(), now);
}

/// Whether a tab without a task, on this machine, still runs the agent or
/// the script that starts it.
pub(crate) fn tab_runs_session(agent: Agent, terminal: &Terminal) -> bool {
    match agent {
        Agent::Claude => crate::runs_claude_or_preview(terminal),
        Agent::Pi => pi_driver::tab_shows_session(terminal),
        Agent::Terminal => terminal_driver::tab_shows_session(terminal),
    }
}

/// Whether the tab runs the agent itself, past its start script.
pub(crate) fn tab_runs_agent(agent: Agent, terminal: &Terminal) -> bool {
    match agent {
        Agent::Claude => crate::runs_claude_attach(terminal),
        Agent::Pi => pi_driver::tab_runs_pi(terminal),
        Agent::Terminal => terminal_driver::tab_runs_shell(terminal),
    }
}

/// Whether the tab still runs the script that starts its session.
pub(crate) fn tab_starts_session(agent: Agent, terminal: &Terminal) -> bool {
    match agent {
        Agent::Claude => crate::starts_session(terminal),
        Agent::Pi => pi_driver::tab_starts_session(terminal),
        Agent::Terminal => terminal_driver::tab_starts_session(terminal),
    }
}

/// Whether a tab whose task runs still shows its session while the host
/// doesn't list the session as running, as before the session registered
/// there or when the host couldn't be read. Claude's task goes on to
/// Claude's list of sessions and to other sessions, so only its title
/// tells, and only while that is still the start script's. The task of pi
/// and of a terminal ends with the session, so their tab shows it while
/// the task runs, also once pi or the shell titled the tab.
pub(crate) fn tab_shows_unlisted_session(agent: Agent, terminal: &Terminal) -> bool {
    match agent {
        Agent::Claude => crate::starts_session(terminal),
        Agent::Pi => pi_driver::tab_shows_session(terminal),
        Agent::Terminal => terminal_driver::tab_shows_session(terminal),
    }
}

/// Whether `job_id` is the name of the `zed-term` that keeps a plain Claude
/// (`claude-<uuid>`, see [`claude_sessions::LiveSession::plain`]); a
/// background job of Claude Code has eight hex digits. Its keeper stops it
/// and knows the tabs that show it, where Claude Code's commands and a
/// count of `claude attach` processes are for background jobs.
pub(crate) fn keeps_plain_claude(agent: Agent, job_id: &str) -> bool {
    agent == Agent::Claude && job_id.starts_with("claude-")
}

/// How many terminals on the host of `workspace` show the background
/// session `job_id` besides `ours` (see [`remote::other_attach_clients`]).
pub(crate) async fn other_remote_viewers(
    agent: Agent,
    workspace: &WeakEntity<Workspace>,
    job_id: &str,
    ours: usize,
    wait_for_ours: bool,
    cx: &mut AsyncApp,
) -> Result<usize> {
    match agent {
        // The keeper of a plain Claude checks its tabs as it stops.
        Agent::Claude if keeps_plain_claude(agent, job_id) => Ok(0),
        Agent::Claude => {
            remote::other_attach_clients(workspace, job_id, ours, wait_for_ours, cx).await
        }
        Agent::Pi => pi_driver::other_remote_viewers(workspace, job_id, ours, cx).await,
        Agent::Terminal => {
            terminal_driver::other_remote_viewers(workspace, job_id, ours, cx).await
        }
    }
}

/// [`other_remote_viewers`] for a background session on this machine.
pub(crate) async fn other_local_viewers(
    agent: Agent,
    job_id: &str,
    ours: usize,
    wait_for_ours: bool,
) -> Result<usize> {
    match agent {
        Agent::Claude if keeps_plain_claude(agent, job_id) => Ok(0),
        Agent::Claude => crate::other_local_attach_clients(job_id, ours, wait_for_ours).await,
        // For pi and what else `zed-term` keeps, the Stop checks the tabs
        // itself.
        Agent::Pi | Agent::Terminal => Ok(0),
    }
}

/// Ends the session `session_id` on the host of `workspace`, unless, with
/// `only_if_idle`, it works or more terminals than that show it, and tells
/// whether it stopped anything (see [`remote::stop_session`]).
#[allow(clippy::too_many_arguments)]
pub(crate) async fn stop_remote(
    agent: Agent,
    workspace: &WeakEntity<Workspace>,
    pid: u32,
    session_id: &str,
    job_id: &str,
    background: bool,
    only_if_idle: Option<usize>,
    cx: &mut AsyncApp,
) -> Result<bool> {
    match agent {
        Agent::Claude => {
            remote::stop_session(
                workspace,
                pid,
                session_id,
                job_id,
                background,
                only_if_idle,
                cx,
            )
            .await
        }
        Agent::Pi => {
            pi_driver::stop_remote(workspace, pid, session_id, job_id, only_if_idle, cx).await
        }
        Agent::Terminal => {
            terminal_driver::stop_remote(workspace, pid, session_id, only_if_idle, cx).await
        }
    }
}

/// Asks the session's process `pid` on this machine to end: Claude and pi
/// on SIGTERM, a shell on SIGHUP, as when its terminal closes (it ignores
/// SIGTERM).
pub(crate) fn ask_local_to_stop(agent: Agent, pid: u32) -> std::io::Result<()> {
    match agent {
        Agent::Claude | Agent::Pi => claude_sessions::stop_session(pid),
        Agent::Terminal => claude_sessions::hang_up_session(pid),
    }
}

/// Ends the background session `job_id`, of the process `pid`, on this
/// machine, and tells whether it did. With `only_if_idle`, one that works or
/// that more terminals than that show keeps running, where the agent can
/// tell. `linked_tabs` are the tabs this Zed linked to the session
/// ([`crate::keeper_tabs_of`]), which the keeper of a plain Claude takes
/// for ours.
pub(crate) async fn stop_local_background(
    agent: Agent,
    session_id: &str,
    job_id: &str,
    pid: u32,
    only_if_idle: Option<usize>,
    linked_tabs: Vec<String>,
) -> Result<bool> {
    match agent {
        Agent::Claude if keeps_plain_claude(agent, job_id) => {
            remote::stop_kept_claude_here(job_id, session_id, only_if_idle.map(|_| linked_tabs))
                .await
        }
        Agent::Claude => crate::stop_local_background_session(job_id)
            .await
            .map(|()| true),
        Agent::Terminal => terminal_driver::stop_local(job_id, only_if_idle.is_some()).await,
        // A pi `zed-term` keeps here, as on a host.
        Agent::Pi => pi_driver::stop_local(pid, job_id, only_if_idle).await,
    }
}

/// Finds the agent on the host of `workspace`, and puts its integration
/// there; `None` when it isn't installed. Only for agents that
/// [`Agent::needs_detection`].
pub(crate) async fn detect(
    agent: Agent,
    workspace: &WeakEntity<Workspace>,
    cx: &mut AsyncApp,
) -> Result<bool> {
    match agent {
        Agent::Claude | Agent::Terminal => Ok(true),
        Agent::Pi => Ok(pi_driver::detect(workspace, cx).await?.is_some()),
    }
}

/// What of the agent runs on the host of `workspace`, which Zed names
/// `host`. Claude's read is the reader's own (`remote::watch`).
pub(crate) async fn read_running(
    agent: Agent,
    workspace: &WeakEntity<Workspace>,
    host: &str,
    cx: &mut AsyncApp,
) -> Result<collections::HashMap<String, claude_sessions::LiveSession>> {
    match agent {
        Agent::Claude => anyhow::bail!("Claude's running sessions are read by the host's reader"),
        Agent::Pi => pi_driver::read_running(workspace, host, cx).await,
        Agent::Terminal => terminal_driver::read_running(workspace, host, cx).await,
    }
}

/// The agent's sessions of the project folder `root` on the host. Claude's
/// come from its ACP adapter (`remote::list_sessions`).
pub(crate) async fn list_remote_folder(
    agent: Agent,
    workspace: &WeakEntity<Workspace>,
    host: &str,
    root: &std::path::Path,
    cx: &mut AsyncApp,
) -> Result<Vec<claude_sessions::ClaudeSession>> {
    match agent {
        Agent::Claude => anyhow::bail!("Claude's sessions are listed through its ACP adapter"),
        Agent::Pi => pi_driver::list_folder(workspace, host, root, cx).await,
        // A terminal has no history: only the ones that run show.
        Agent::Terminal => Ok(Vec::new()),
    }
}

/// The agent's sessions of `root` on `host` as listed last, for when a list
/// fails.
pub(crate) fn listed_before(
    agent: Agent,
    host: &str,
    root: &std::path::Path,
) -> Vec<claude_sessions::ClaudeSession> {
    match agent {
        Agent::Claude | Agent::Terminal => Vec::new(),
        Agent::Pi => pi_driver::listed_before(host, root),
    }
}

/// The file, under the sidebar's script folder on this machine, and the
/// text of the agent's start script. Claude's is `attach.sh`, run through
/// `Command::Attach`.
pub(crate) fn launch_script(agent: Agent) -> (&'static str, &'static str) {
    match agent {
        Agent::Claude => ("attach.sh", remote::ATTACH_SH),
        Agent::Pi => ("pi/attach.sh", pi_driver::ATTACH_SH),
        Agent::Terminal => ("terminal/attach.sh", terminal_driver::ATTACH_SH),
    }
}

/// Whether the agent's start script takes `args`, which go into a command
/// line.
pub(crate) fn valid_launch_args(agent: Agent, args: &[String]) -> bool {
    match agent {
        Agent::Claude => remote::valid_script_args(args),
        Agent::Pi => pi_driver::valid_launch_args(args),
        Agent::Terminal => terminal_driver::valid_launch_args(args),
    }
}

/// Whether a tab of the agent on this machine runs its start script, typed
/// into the tab's shell; a terminal's tab is its shell itself, which the
/// sidebar records ([`record_local`]).
pub(crate) fn types_into_local_shell(agent: Agent) -> bool {
    match agent {
        Agent::Claude | Agent::Pi => true,
        // Through `zed-term` when this Zed carries it for this machine;
        // otherwise the tab's shell is the terminal.
        Agent::Terminal => terminal_driver::local_keeper_available(),
    }
}

/// Whether the command typed into a tab on this machine takes the shell's
/// place, so the tab closes with the session, as a terminal's does.
pub(crate) fn replaces_local_shell(agent: Agent) -> bool {
    match agent {
        Agent::Terminal => true,
        Agent::Claude | Agent::Pi => false,
    }
}

/// [`remote_args`] for a tab on this machine.
pub(crate) async fn local_args(
    agent: Agent,
    args: Vec<String>,
    cx: &mut AsyncApp,
) -> Result<Vec<String>> {
    match agent {
        Agent::Terminal => terminal_driver::local_keeper_args(&args, cx).await,
        Agent::Claude | Agent::Pi => Ok(args),
    }
}

/// Records the session `args` start, for an agent whose tab on this machine
/// is the shell `pid` itself, in the project folder `folder`.
pub(crate) fn record_local(
    agent: Agent,
    args: &[String],
    pid: u32,
    folder: &std::path::Path,
) -> Result<()> {
    match agent {
        Agent::Claude | Agent::Pi => anyhow::bail!("{} runs its start script", agent.label()),
        Agent::Terminal => terminal_driver::record_local(args, pid, folder),
    }
}

/// The program and arguments that run the agent's start script on an SSH
/// host other than Windows, from a file there (see
/// [`remote::script_on_host`]).
pub(crate) async fn remote_launch(
    agent: Agent,
    workspace: &WeakEntity<Workspace>,
    args: &[String],
    cx: &mut AsyncApp,
) -> Result<(String, Vec<String>)> {
    anyhow::ensure!(
        valid_launch_args(agent, args),
        "the {} start script doesn't take {args:?}",
        agent.label()
    );
    let (_, script) = launch_script(agent);
    remote::script_on_host(workspace, host_file_label(agent), script, args, cx).await
}

/// What the file of the agent's start script on an SSH host is called
/// after.
pub(crate) fn host_file_label(agent: Agent) -> &'static str {
    match agent {
        Agent::Claude => "attach-claude",
        Agent::Pi => "attach-pi",
        Agent::Terminal => "attach-terminal",
    }
}

/// The id a new session of the agent gets from the sidebar, which starts it
/// with it; `None` for Claude, whose new tab names its job in its title.
pub(crate) fn new_session_id(agent: Agent) -> Option<String> {
    match agent {
        Agent::Claude => None,
        Agent::Pi => Some(uuid::Uuid::now_v7().to_string()),
        Agent::Terminal => Some(uuid::Uuid::new_v4().to_string()),
    }
}

/// A name for a tmux server of the agent's own, used where the start script
/// keeps the agent in one.
fn new_attach_name(agent: Agent) -> String {
    match agent {
        Agent::Claude | Agent::Terminal => String::new(),
        Agent::Pi => format!("pi-{}", uuid::Uuid::new_v4()),
    }
}

/// The command of a tab that opens session `session_id`, for an agent with
/// a start script of its own; Claude's tabs open through `attach.sh` or a
/// preview. `attach_name` is where it runs now, if the sidebar keeps it.
pub(crate) fn open_command(
    agent: Agent,
    session_id: &str,
    attach_name: Option<String>,
) -> Option<crate::Command> {
    match agent {
        Agent::Claude => None,
        Agent::Pi => Some(crate::Command::Agent(
            agent,
            vec![
                "open".into(),
                session_id.into(),
                attach_name.unwrap_or_else(|| new_attach_name(agent)),
            ],
        )),
        // Its tmux server is named after it.
        Agent::Terminal => Some(crate::Command::Agent(
            agent,
            vec!["open".into(), session_id.into()],
        )),
    }
}

/// The command of a tab that starts a new session with id `session_id`
/// ([`new_session_id`]).
pub(crate) fn new_command(agent: Agent, session_id: &str) -> crate::Command {
    match agent {
        Agent::Claude => crate::Command::Attach(vec!["new".into()]),
        Agent::Pi => crate::Command::Agent(
            agent,
            vec!["new".into(), session_id.into(), new_attach_name(agent)],
        ),
        Agent::Terminal => {
            crate::Command::Agent(agent, vec!["new".into(), session_id.into()])
        }
    }
}

/// The command of a tab that forks `source_id` into the new session
/// `session_id`, for agents that [`Agent::can_fork`].
pub(crate) fn fork_command(agent: Agent, session_id: &str, source_id: &str) -> crate::Command {
    match agent {
        Agent::Claude => crate::Command::Attach(vec!["fork".into(), source_id.into()]),
        // Not offered; a new terminal in the same folder.
        Agent::Terminal => new_command(agent, session_id),
        Agent::Pi => crate::Command::Agent(
            agent,
            vec![
                "fork".into(),
                session_id.into(),
                new_attach_name(agent),
                source_id.into(),
            ],
        ),
    }
}

/// Whether a click that opens a session of the agent on an SSH host shows
/// it in the new tab while another tab shows it, which then watches; the
/// tab's script takes `take` for that.
pub(crate) fn click_takes_over(agent: Agent) -> bool {
    match agent {
        Agent::Terminal => true,
        Agent::Claude | Agent::Pi => false,
    }
}

/// The command `program args` of a tab on the host of `workspace`, run
/// through `env` with what tells the agent's start script to have `zed-term`
/// keep the session, when the host has it (see
/// [`terminal_driver::keeper_env`]); `take` for a tab a click opened, which
/// shows the session while another tab does. Claude's command gets that in
/// [`remote::attach_command`], and a terminal's in its arguments.
pub(crate) async fn kept_launch(
    agent: Agent,
    workspace: &WeakEntity<Workspace>,
    program: String,
    args: Vec<String>,
    previous: &[String],
    take: bool,
    cx: &mut AsyncApp,
) -> (String, Vec<String>) {
    match agent {
        Agent::Pi => {
            let mut env = terminal_driver::keeper_env(workspace, previous, cx).await;
            if env.is_empty() {
                return (program, args);
            }
            if take {
                env.push("ZED_TERM_TAKE=1".into());
            }
            env.push(program);
            env.extend(args);
            ("env".into(), env)
        }
        Agent::Claude | Agent::Terminal => (program, args),
    }
}

/// The script arguments `args` of a tab on the host of `workspace` with
/// what the host needs for them: a terminal's tab gets the `zed-term` that
/// keeps it and its ids, see [`terminal_driver::keeper_args`].
pub(crate) async fn remote_args(
    agent: Agent,
    workspace: &WeakEntity<Workspace>,
    args: Vec<String>,
    cx: &mut AsyncApp,
) -> Result<Vec<String>> {
    match agent {
        Agent::Terminal => terminal_driver::keeper_args(workspace, &args, cx).await,
        Agent::Claude | Agent::Pi => Ok(args),
    }
}

/// The program and arguments that show session `session_id` again in a tab
/// whose connection dropped, without starting it if it stopped meanwhile.
/// `previous` is what the tab ran before.
pub(crate) async fn again_launch(
    agent: Agent,
    workspace: &WeakEntity<Workspace>,
    session_id: &str,
    attach_name: Option<String>,
    previous: &[String],
    cx: &mut AsyncApp,
) -> Result<(String, Vec<String>)> {
    match agent {
        Agent::Claude => {
            let args = vec![
                "open".to_string(),
                session_id.to_string(),
                "again".to_string(),
            ];
            remote::attach_command(workspace, &args, None, previous, cx).await
        }
        Agent::Pi => {
            let (program, args) = remote_launch(
                agent,
                workspace,
                &[
                    "again".into(),
                    session_id.into(),
                    attach_name.unwrap_or_else(|| "-".into()),
                ],
                cx,
            )
            .await?;
            Ok(kept_launch(agent, workspace, program, args, previous, false, cx).await)
        }
        Agent::Terminal => {
            // `sh -c <script> sh <arguments>`.
            let previous = previous.get(3..).unwrap_or_default();
            let args = terminal_driver::again_args(workspace, session_id, previous, cx).await?;
            remote_launch(agent, workspace, &args, cx).await
        }
    }
}

/// Hands `text`, the box's message as `@path` mentions and all, to the
/// session `session_id` through the agent's extension
/// ([`claude_sessions::Channel::Extension`]), on the host of `workspace` or
/// this machine.
pub(crate) async fn deliver(
    agent: Agent,
    workspace: Option<&WeakEntity<Workspace>>,
    session_id: &str,
    live: &claude_sessions::LiveSession,
    text: &str,
    cx: &mut AsyncApp,
) -> Result<()> {
    match agent {
        Agent::Claude => anyhow::bail!("Claude's box pastes into its input row"),
        Agent::Terminal => anyhow::bail!("a terminal has no message box"),
        Agent::Pi => {
            let message = pi_driver::message_for(session_id, live, text)?;
            pi_driver::deliver(workspace, live.pid, &message, cx).await
        }
    }
}
