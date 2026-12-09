//! Lists the Claude Code CLI sessions stored under `~/.claude/projects` and
//! tracks the live status of running ones through the registry files Claude
//! Code writes to `~/.claude/sessions/<pid>.json`. Sessions of pi, the other
//! agent the sidebar knows, come from [`pi`].

pub mod agent;
pub mod pi;
pub mod terminal;

pub use agent::{Agent, Channel};
// What a search of the transcripts reads of a record is in `claude_index`,
// which `zed-term` on an SSH host uses too.
pub use claude_index::{MessageMatch, reply_text, typed_prompt, your_message};

use aho_corasick::AhoCorasick;
use collections::{HashMap, HashSet};
use fs::Fs;
use futures::StreamExt as _;
use gpui::{App, AppContext as _, Context, Entity, EntityId, Global, Task};
use serde::{Deserialize, Serialize};
use std::{
    fs::File,
    io::{BufRead as _, BufReader, Read as _, Seek as _, SeekFrom},
    path::{Path, PathBuf},
    sync::{Arc, LazyLock},
    time::{Duration, Instant, SystemTime},
};
use util::ResultExt as _;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ClaudeSession {
    pub id: String,
    pub cwd: PathBuf,
    /// Empty for a running session that has no prompt yet.
    pub title: String,
    pub created: SystemTime,
    pub modified: SystemTime,
    pub git_branch: Option<String>,
    /// Started with `--fork-session` or `/branch` from another session.
    pub forked: bool,
    /// The session it was forked from, when that is known.
    #[serde(default)]
    pub forked_from: Option<String>,
    pub stats: SessionStats,
    /// The transcript file; `None` for a running session that has not
    /// written one yet, and for sessions on another host.
    pub path: Option<PathBuf>,
    /// The SSH host the session is on, as Zed names the connection; `None`
    /// for this machine.
    pub host: Option<String>,
    #[serde(default)]
    pub agent: Agent,
}

/// How many of a session's messages [`SessionStats::prompts`] keeps.
pub const MAX_PROMPTS: usize = 100;

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SessionStats {
    /// Messages you typed.
    pub turns: usize,
    pub model: Option<String>,
    /// Tokens in the context when Claude last replied.
    pub context_tokens: Option<u64>,
    /// The size of the context window of Claude's latest request.
    #[serde(default)]
    pub context_window: Option<u64>,
    /// Claude's latest finished turn.
    #[serde(default)]
    pub last_turn: Option<LastTurn>,
    pub last_prompt: Option<String>,
    /// Every message you typed, one per line, for search.
    pub search_text: Arc<str>,
    /// The last [`MAX_PROMPTS`] messages you typed, oldest first, for the
    /// input box's history. Not kept in the cache of SSH folders.
    /// Shared, like `search_text` and `last_reply`: the store and the
    /// sidebar copy every session on each change, and until 2026-11-18 each
    /// copy took these along, 8.6 MB for the 269 transcripts last used on
    /// the devbox.
    #[serde(default, skip_serializing)]
    pub prompts: Arc<Vec<String>>,
    /// The text Claude wrote last, for what Copilot suggests in the message
    /// box. Not kept in the cache of SSH folders.
    #[serde(default, skip_serializing)]
    pub last_reply: Option<Arc<str>>,
    /// How many of `prompts` came after `last_reply`.
    #[serde(default, skip_serializing)]
    pub prompts_after_reply: usize,
    /// What Claude did last; only meaningful while the session is running.
    pub activity: Activity,
    pub cost_usd: Option<f64>,
    pub lines_added: Option<u64>,
    pub lines_removed: Option<u64>,
    /// The title the end of a transcript on another host shows, for a
    /// session no list there has a title for yet.
    pub title: Option<String>,
    /// Whether these come from its transcript. A session on another host has
    /// none until the end of its transcript has been read.
    #[serde(default)]
    pub read: bool,
    /// When Claude's last ScheduleWakeup has it go on by itself, in
    /// milliseconds since 1970 on the session's host; `None` once a later
    /// call stopped it, or with none.
    #[serde(default)]
    pub wakeup_at: Option<u64>,
    /// What an agent's integration says the session does now, shown in
    /// place of the last prompt ([`Reported::activity`]).
    #[serde(default, skip_serializing)]
    pub status_text: Option<String>,
}

/// A turn of Claude's, from a message it got (from you or a background
/// task) to its answer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LastTurn {
    pub duration_ms: u64,
    pub output_tokens: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub enum Activity {
    #[default]
    Thinking,
    /// A tool call such as "Bash · cargo build".
    Tool(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LiveStatus {
    Working,
    NeedsPermission,
    NeedsInput,
    Idle,
}

#[derive(Clone, Debug, PartialEq)]
pub struct LiveSession {
    pub pid: u32,
    pub status: LiveStatus,
    /// When `status` last changed.
    pub status_since: Option<SystemTime>,
    pub cwd: PathBuf,
    pub started_at: Option<SystemTime>,
    /// See [`ClaudeSession::host`].
    pub host: Option<String>,
    /// Started with `claude --bg`, so it runs without a terminal and any
    /// terminal can open it with `claude attach`.
    pub background: bool,
    /// The name Claude Code gave the session, such as "coach log retrieval".
    /// Until it names one, this is the start of the session's id.
    pub name: Option<String>,
    /// Claude's turn is over, but a command it started in the background
    /// still runs, which stopping the session would end.
    pub running_command: bool,
    /// The id `claude attach`, `claude stop` and `claude rm` take. Claude
    /// Code gives a background session this id when it starts, from the
    /// start of its session id, and keeps it when `/clear` moves on to a new
    /// session id, so it isn't always the start of the current one.
    pub job_id: String,
    /// The tmux pane, as `session:@window.%pane`, of an interactive session
    /// typed into a terminal that runs in tmux.
    pub tmux: Option<String>,
    /// The version of Claude Code that runs the session, such as "2.1.309".
    /// A session keeps the version it started with.
    pub version: Option<String>,
    /// What Claude Code's job file of a background session says about its
    /// latest turn.
    pub job: Option<JobState>,
    /// When the session goes on by itself after a ScheduleWakeup, from its
    /// transcript ([`SessionStats::wakeup_at`]).
    pub wakeup_at: Option<SystemTime>,
    pub agent: Agent,
    /// A plain `claude` that the sidebar's `zed-term` keeps (kind
    /// `claude-plain`), as the sidebar starts them since 2026-11-26 where it
    /// has `zed-term`: `background` is set, as it runs without a terminal
    /// and tabs attach to it, `job_id` is its keeper's name, and `job` is
    /// what the sidebar's own hooks wrote about its latest turn
    /// (`zed-term turn`). Claude Code knows it as an interactive session:
    /// `claude attach`, `claude stop` and its job files are not for it.
    pub plain: bool,
    /// `name` is one Claude Code made from the folder, such as "work-ad",
    /// until it names the session after what it is about. It titles a
    /// Claude typed into a terminal; a plain session of the sidebar's own
    /// is a "New session" until it has a name, as a background one is.
    pub name_derived: bool,
    /// What the agent's integration tells about the session, such as pi's
    /// extension; `None` for Claude, whose message box reads its screen.
    pub reported: Option<Reported>,
}

/// What an agent's integration reports about a running session beyond its
/// status.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Reported {
    pub session_file: Option<PathBuf>,
    /// "provider/model id".
    pub model: Option<String>,
    pub thinking: Option<String>,
    pub models: Vec<String>,
    pub commands: Vec<ReportedCommand>,
    pub context_tokens: Option<u64>,
    pub context_window: Option<u64>,
    /// A line on what the session does now, such as what runs in a
    /// terminal.
    pub activity: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ReportedCommand {
    pub name: String,
    pub description: String,
    /// Where the command comes from, as the agent names it.
    pub source: String,
}

/// What Claude Code (2.1.309) writes about a background session's latest
/// turn in `~/.claude/jobs/<job id>/state.json`, written within milliseconds
/// of its registry file, before or after it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct JobState {
    /// "working", "blocked" (it waits for you), "done", "failed" or
    /// "stopped". Claude also leaves "working" after some turns that ended,
    /// so only "blocked" and "failed" tell something.
    pub state: Option<String>,
    /// "active" while its turn runs, "blocked" or "idle" once it ended.
    pub tempo: Option<String>,
    /// What it needs you to do while it is blocked, often its question.
    pub needs: Option<String>,
    /// A line on how it went: its progress, the error it stopped with, or
    /// at times the message it got.
    pub detail: Option<String>,
    pub updated_at: Option<SystemTime>,
}

impl JobState {
    /// From a job file, or from the fields of one a host printed.
    pub fn from_json(value: &serde_json::Value) -> Self {
        let text = |key: &str| {
            value
                .get(key)
                .and_then(|value| value.as_str())
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .map(str::to_string)
        };
        Self {
            state: text("state"),
            tempo: text("tempo"),
            needs: text("needs"),
            detail: text("detail"),
            updated_at: text("updatedAt")
                .and_then(|stamp| timestamp_ms(&stamp))
                .and_then(|ms| u64::try_from(ms).ok())
                .map(from_millis),
        }
    }
}

/// Where the sidebar's hooks write how the turns of plain Claudes ended, on
/// this machine: `~/.cache/zed-claude/turns/<session id>`.
pub fn turns_dir() -> PathBuf {
    util::paths::home_dir()
        .join(".cache")
        .join("zed-claude")
        .join("turns")
}

/// `time` on this machine's clock, such as "07:00".
pub fn clock_time(time: SystemTime) -> String {
    chrono::DateTime::<chrono::Local>::from(time)
        .format("%H:%M")
        .to_string()
}

impl LiveSession {
    /// Whether it waits for the time a ScheduleWakeup set, after which it
    /// goes on by itself.
    pub fn waits_for_wakeup(&self, now: SystemTime) -> bool {
        self.status == LiveStatus::Idle && self.wakeup_at.is_some_and(|at| at > now)
    }

    /// Its turn is over, but something it started goes on, which stopping
    /// the session would end: a command in the background, or a wakeup.
    pub fn has_work_left(&self, now: SystemTime) -> bool {
        self.running_command || self.waits_for_wakeup(now)
    }

    /// The pid of a session on this machine. A remote session's pid belongs
    /// to its host, so it must never be compared with local processes or
    /// sent signals.
    pub fn local_pid(&self) -> Option<u32> {
        self.host.is_none().then_some(self.pid)
    }

    /// The pid of a Claude on this machine that is a terminal's program. A
    /// background session runs without one, and terminals attach to it.
    pub fn terminal_pid(&self) -> Option<u32> {
        self.local_pid().filter(|_| !self.background)
    }
}

struct GlobalClaudeSessionStore(Entity<ClaudeSessionStore>);
impl Global for GlobalClaudeSessionStore {}

/// An SSH folder: the host as Zed names the connection, and the folder's
/// path on it.
pub type RemoteFolderKey = (String, PathBuf);

/// The SSH folder a workspace reads.
#[derive(PartialEq)]
struct RemoteSessions {
    folder: RemoteFolderKey,
    /// The folder's sessions, as its host lists them.
    history: Vec<ClaudeSession>,
    /// Creation times that keep the folder's sessions in place.
    created: HashMap<String, SystemTime>,
    /// Whether the workspace's connection to the host is up.
    connected: bool,
}

/// What runs on an SSH host. Every workspace on the host shows it, and one
/// of them, the host's reader, keeps it current.
#[derive(Default)]
struct HostSessions {
    /// Every session running on the host, in any folder and of any agent,
    /// as the newest successful reads found them. When two agents name the
    /// same id, the one first in [`Agent::ALL`] keeps it.
    live: HashMap<String, LiveSession>,
    /// What each agent's reads found, as they are read apart.
    reads: HashMap<Agent, AgentRead>,
    /// What the ends of the running sessions' transcripts showed, for the
    /// agents that have them ([`Agent::reads_transcript_tails`]).
    stats: HashMap<String, SessionStats>,
    /// When the sessions' transcripts were created, which the host's lists
    /// of earlier sessions don't say.
    created: HashMap<String, SystemTime>,
    /// See [`ClaudeSessionStore::host_reader`].
    reader: Option<EntityId>,
    /// Ids two agents use, logged once.
    collisions: HashSet<String>,
}

/// What one agent's reads of a host found.
#[derive(Default)]
struct AgentRead {
    live: HashMap<String, LiveSession>,
    /// When the newest successful read started. A read that started earlier
    /// and ended later knows nothing newer.
    read_at: Option<Instant>,
    /// Whether the agent was read since a workspace last connected to the
    /// host.
    fresh: bool,
    /// The workspace whose read is in progress and when it started, so the
    /// workspaces on the host don't all read it at once.
    reading_since: Option<(EntityId, Instant)>,
    /// Reads that failed since the last one that worked.
    failures: u32,
}

impl HostSessions {
    /// Takes what a read of `agent` that started at `read_at` found, unless
    /// a read that started later was taken first, and tells whether what
    /// runs changed.
    fn take_read(
        &mut self,
        agent: Agent,
        mut live: HashMap<String, LiveSession>,
        read_at: Instant,
    ) -> bool {
        let read = self.reads.entry(agent).or_default();
        if read.read_at.is_some_and(|newest| newest > read_at) {
            return false;
        }
        // Two reads close together can see a change of status in either
        // order, and a status going back would announce it again.
        for (id, session) in &mut live {
            if let Some(known) = read.live.get(id)
                && known.status_since > session.status_since
            {
                session.status = known.status;
                session.status_since = known.status_since;
                session.running_command = known.running_command;
                session.job = known.job.clone();
            }
        }
        read.read_at = Some(read_at);
        read.failures = 0;
        let was_fresh = std::mem::replace(&mut read.fresh, true);
        if was_fresh && read.live == live {
            return false;
        }
        if agent.reads_transcript_tails() {
            self.stats.retain(|id, _| live.contains_key(id));
        }
        read.live = live;
        self.rebuild_live();
        true
    }

    /// Whether `live` has the Claude sessions the host's list has, read
    /// since a workspace connected.
    fn lists(&self, live: &HashMap<String, LiveSession>) -> bool {
        self.read(Agent::Claude).is_some_and(|read| {
            read.fresh
                && read.live.len() == live.len()
                && live.keys().all(|id| read.live.contains_key(id))
        })
    }

    /// Notes a read of `agent` that failed, and tells whether its sessions
    /// stopped counting as running ([`Agent::drops_running_after_failures`]).
    fn note_failed_read(&mut self, agent: Agent) -> bool {
        let read = self.reads.entry(agent).or_default();
        read.failures += 1;
        let Some(limit) = agent.drops_running_after_failures() else {
            return false;
        };
        if read.failures < limit || read.live.is_empty() {
            return false;
        }
        read.live.clear();
        self.rebuild_live();
        true
    }

    fn rebuild_live(&mut self) {
        let mut live: HashMap<String, LiveSession> = HashMap::default();
        for agent in Agent::ALL {
            let Some(read) = self.reads.get(&agent) else {
                continue;
            };
            for (id, session) in &read.live {
                if live.contains_key(id) {
                    warn_collision(&mut self.collisions, agent, id);
                    continue;
                }
                live.insert(id.clone(), session.clone());
            }
        }
        self.live = live;
    }

    fn read(&self, agent: Agent) -> Option<&AgentRead> {
        self.reads.get(&agent)
    }

    /// A host whose Claude sessions were read at `read_at`, for tests.
    #[cfg(test)]
    fn read_by_claude(live: HashMap<String, LiveSession>, read_at: Instant) -> Self {
        let mut host = HostSessions::default();
        host.reads.insert(
            Agent::Claude,
            AgentRead {
                live,
                read_at: Some(read_at),
                fresh: true,
                ..AgentRead::default()
            },
        );
        host.rebuild_live();
        host
    }
}

/// A stop of the sidebar that is on its way, see
/// [`ClaudeSessionStore::start_stopping`].
struct Stopping {
    began: Instant,
    /// Since when its row shows again, and the session as it ran then: the
    /// row stays as it was until the stop is over, also once the session's
    /// files or its host no longer list it.
    shown: Option<(Instant, LiveSession)>,
}

pub struct ClaudeSessionStore {
    /// Interactive sessions here and in the remote folders, most recently
    /// created first.
    sessions: Vec<ClaudeSession>,
    /// Running sessions keyed by session id.
    live: HashMap<String, LiveSession>,
    local_sessions: Vec<ClaudeSession>,
    local_live: HashMap<String, LiveSession>,
    /// What the latest scan of each agent found on this machine, which
    /// `local_sessions` and `local_live` join.
    local_scans: HashMap<Agent, (Vec<ClaudeSession>, HashMap<String, LiveSession>)>,
    /// Ids two agents use on this machine, logged once.
    local_collisions: HashSet<String>,
    /// The SSH folders the workspaces read, keyed by workspace.
    remote: HashMap<EntityId, RemoteSessions>,
    /// What runs on each SSH host.
    hosts: HashMap<String, HostSessions>,
    /// Changes whenever what runs on an SSH host, or which workspace reads
    /// it, changes.
    host_generation: u64,
    /// The last list read from each SSH folder, shown while no workspace
    /// is connected to it.
    cached_remote: HashMap<RemoteFolderKey, Vec<ClaudeSession>>,
    /// Why a workspace couldn't list its folder's history, while it never
    /// could since it connected.
    history_errors: HashMap<EntityId, String>,
    /// The workspaces whose host listed their folder's sessions since they
    /// connected; until then a folder shows the list cached from before.
    listed: HashSet<EntityId>,
    /// Sessions the sidebar started as forks, with the session each was
    /// forked from when the sidebar knows it. A fork shows up before its
    /// transcript tells its original, and older transcripts don't tell.
    forks: HashMap<String, Option<String>>,
    /// The agents found on each machine, `None` for this one, of those the
    /// sidebar looks for ([`Agent::needs_detection`]). Only there can the
    /// sidebar start their sessions.
    installed: HashSet<(Option<String>, Agent)>,
    /// Sessions a Stop of the sidebar is ending, with when each stop began
    /// and whether its row shows again. They count as not running from
    /// the click on, for every window and everything that reads what runs
    /// ([`Self::live`], [`Self::live_sessions`]), so the row, the counts
    /// and the alerts don't wait for the stop command (the owner,
    /// 2026-11-22: "why isn't it closed at once and the rest done in the
    /// background?"; the 36 stops of the usage record took 0.5 s at the
    /// middle and up to 4.6 s). One whose stop takes long is listed again
    /// ([`Self::show_stopping`]), for its row to say that it is stopping:
    /// a session that ran on for the 30 s a stop can hang had no row and
    /// no tab (a review on 2026-11-22). The lists the scans and the hosts
    /// gave stay as read, see [`Self::still_listed`].
    stopping: HashMap<String, Stopping>,
    loaded: bool,
    _tasks: Vec<Task<()>>,
}

impl ClaudeSessionStore {
    pub fn init_global(cx: &mut App) {
        if cx.has_global::<GlobalClaudeSessionStore>() {
            return;
        }
        let claude_dir = util::paths::home_dir().join(".claude");
        let store = cx.new(|cx| Self::new(claude_dir, cx));
        cx.set_global(GlobalClaudeSessionStore(store));
    }

    pub fn global(cx: &App) -> Entity<Self> {
        cx.global::<GlobalClaudeSessionStore>().0.clone()
    }

    pub fn try_global(cx: &App) -> Option<Entity<Self>> {
        cx.try_global::<GlobalClaudeSessionStore>()
            .map(|store| store.0.clone())
    }

    pub fn sessions(&self) -> &[ClaudeSession] {
        &self.sessions
    }

    /// Whether the first scan of the session files has finished.
    pub fn is_loaded(&self) -> bool {
        self.loaded
    }

    /// Whether the first scan of `agent`'s files on this machine is in.
    /// Claude's comes first, and the store counts as loaded with it.
    pub fn has_scanned_local(&self, agent: Agent) -> bool {
        self.local_scans.contains_key(&agent)
    }

    pub fn live(&self, session_id: &str) -> Option<&LiveSession> {
        match self.stopping.get(session_id) {
            None => self.live.get(session_id),
            Some(stopping) => stopping.shown.as_ref().map(|(_, live)| live),
        }
    }

    pub fn live_sessions(&self) -> impl Iterator<Item = (&str, &LiveSession)> {
        self.live
            .iter()
            .filter(|(id, _)| !self.stopping.contains_key(*id))
            .chain(self.stopping.iter().filter_map(|(id, stopping)| {
                let (_, live) = stopping.shown.as_ref()?;
                Some((id, live))
            }))
            .map(|(id, live)| (id.as_str(), live))
    }

    /// Leaves the session out of what runs while its stop, which began at
    /// `began`, is on its way. Tells whether this stop is the one that
    /// stops it: not when another one, as of another window, already does.
    pub fn start_stopping(
        &mut self,
        session_id: &str,
        began: Instant,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.stopping.contains_key(session_id) {
            return false;
        }
        self.stopping.insert(
            session_id.to_string(),
            Stopping {
                began,
                shown: None,
            },
        );
        cx.notify();
        true
    }

    /// Lists the session again, from `now` on, while the stop that began
    /// at `began` is still on its way, for its row to say so. Not one that
    /// its files or its host no longer list.
    pub fn show_stopping(
        &mut self,
        session_id: &str,
        began: Instant,
        now: Instant,
        cx: &mut Context<Self>,
    ) {
        let Some(live) = self.live.get(session_id) else {
            return;
        };
        if let Some(stopping) = self.stopping.get_mut(session_id)
            && stopping.began == began
            && stopping.shown.is_none()
        {
            stopping.shown = Some((now, live.clone()));
            cx.notify();
        }
    }

    /// The stop of the session is over or failed: the session counts as
    /// what its files or its host say.
    pub fn end_stopping(&mut self, session_id: &str, cx: &mut Context<Self>) {
        if self.stopping.remove(session_id).is_some() {
            cx.notify();
        }
    }

    pub fn is_stopping(&self, session_id: &str) -> bool {
        self.stopping.contains_key(session_id)
    }

    /// Whether the session is listed as running with its stop on its way,
    /// see [`Self::show_stopping`].
    pub fn shows_stopping(&self, session_id: &str) -> bool {
        self.shows_stopping_since(session_id).is_some()
    }

    pub fn shows_stopping_since(&self, session_id: &str) -> Option<Instant> {
        let (since, _) = self.stopping.get(session_id)?.shown.as_ref()?;
        Some(*since)
    }

    /// Whether the latest scan or read of its host still lists the session
    /// as running, also while its stop is on its way.
    pub fn still_listed(&self, session_id: &str) -> bool {
        self.live.contains_key(session_id)
    }

    /// Takes what a scan of `agent`'s files on this machine found. The
    /// store counts as loaded once Claude's first scan is in. Public for
    /// the sidebar's tests, which list a session of this machine with it.
    pub fn set_local_scan(
        &mut self,
        agent: Agent,
        sessions: Vec<ClaudeSession>,
        live: HashMap<String, LiveSession>,
        cx: &mut Context<Self>,
    ) {
        let loads = agent == Agent::Claude && !self.loaded;
        let known = self.local_scans.get(&agent);
        if !loads && known.is_some_and(|(known_sessions, known_live)| {
            *known_sessions == sessions && *known_live == live
        }) {
            return;
        }
        self.local_scans.insert(agent, (sessions, live));
        let mut sessions: Vec<ClaudeSession> = Vec::new();
        let mut live: HashMap<String, LiveSession> = HashMap::default();
        let mut ids: HashSet<String> = HashSet::default();
        for agent in Agent::ALL {
            let Some((agent_sessions, agent_live)) = self.local_scans.get(&agent) else {
                continue;
            };
            // An id two agents use stays with the one listed first. `ids`
            // holds the earlier agents' sessions here, as this agent's own
            // go in after its running ones.
            for (id, session) in agent_live {
                if live.contains_key(id) || ids.contains(id) {
                    warn_collision(&mut self.local_collisions, agent, id);
                    continue;
                }
                live.insert(id.clone(), session.clone());
            }
            for session in agent_sessions {
                if ids.insert(session.id.clone()) {
                    sessions.push(session.clone());
                } else {
                    warn_collision(&mut self.local_collisions, agent, &session.id);
                }
            }
        }
        sort_by_creation(&mut sessions);
        add_new_live_sessions(&mut sessions, &live);
        if loads {
            self.loaded = true;
        }
        self.local_sessions = sessions;
        self.local_live = live;
        self.merge();
        cx.notify();
    }

    /// Replaces the earlier sessions of the SSH folder the workspace `owner`
    /// reads, and the creation times that keep its sessions in place. What
    /// runs there comes from the host, see [`Self::set_host_running`].
    pub fn set_remote_sessions(
        &mut self,
        owner: EntityId,
        folder: RemoteFolderKey,
        history: Vec<ClaudeSession>,
        created: &HashMap<String, SystemTime>,
        cx: &mut Context<Self>,
    ) {
        let remote = RemoteSessions {
            folder,
            history,
            created: created.clone(),
            connected: true,
        };
        if self.remote.get(&owner) == Some(&remote) {
            return;
        }
        let host = remote.folder.0.clone();
        let host_sessions = self.hosts.get(&host);
        let listed: HashSet<&str> = remote
            .history
            .iter()
            .map(|session| session.id.as_str())
            .collect();
        // A running session the host doesn't list yet may never get there,
        // and would stay as an empty row once the folder is closed.
        let cached = folder_sessions(&remote, host_sessions)
        .into_iter()
        .filter(|session| listed.contains(session.id.as_str()))
        .collect();
        self.cached_remote.insert(remote.folder.clone(), cached);
        let joined = self
            .remote
            .insert(owner, remote)
            .is_none_or(|known| !known.connected);
        if joined {
            self.joined_host(&host);
        }
        self.merge();
        cx.notify();
    }

    /// Tells whether the workspace `owner` is connected to its SSH host.
    /// Only a connected workspace reads the host.
    pub fn set_remote_connected(&mut self, owner: EntityId, connected: bool, cx: &mut Context<Self>) {
        let Some(remote) = self.remote.get_mut(&owner) else {
            return;
        };
        if remote.connected == connected {
            return;
        }
        remote.connected = connected;
        let host = remote.folder.0.clone();
        if !connected {
            self.listed.remove(&owner);
        }
        if connected {
            self.joined_host(&host);
        } else {
            if !self.is_connected_to(&host)
                && let Some(host_sessions) = self.hosts.get_mut(&host)
            {
                for read in host_sessions.reads.values_mut() {
                    read.fresh = false;
                }
            }
            self.elect_reader(&host);
        }
        self.host_generation += 1;
        cx.notify();
    }

    fn joined_host(&mut self, host: &str) {
        self.hosts.entry(host.to_string()).or_default();
        self.elect_reader(host);
    }

    fn is_connected_to(&self, host: &str) -> bool {
        self.remote
            .values()
            .any(|remote| remote.connected && remote.folder.0 == host)
    }

    /// Keeps the host's reader while it is connected; otherwise the
    /// connected workspace with the lowest id takes over.
    fn elect_reader(&mut self, host: &str) {
        let Some(host_sessions) = self.hosts.get(host) else {
            return;
        };
        let keeps = host_sessions.reader.is_some_and(|reader| {
            self.remote
                .get(&reader)
                .is_some_and(|remote| remote.connected && remote.folder.0 == host)
        });
        if keeps {
            return;
        }
        let reader = self
            .remote
            .iter()
            .filter(|(_, remote)| remote.connected && remote.folder.0 == host)
            .map(|(owner, _)| *owner)
            .min();
        if let Some(host_sessions) = self.hosts.get_mut(host)
            && host_sessions.reader != reader
        {
            host_sessions.reader = reader;
            self.host_generation += 1;
        }
    }

    /// The workspace that reads the SSH host `host` for every workspace on
    /// it: it watches Claude's files there, reads which sessions run and the
    /// ends of their transcripts, and lists the folders no workspace has
    /// open.
    pub fn host_reader(&self, host: &str) -> Option<EntityId> {
        self.hosts.get(host)?.reader
    }

    /// Replaces what runs on `host` with what a read that started at
    /// `read_at` found, unless a read that started later was stored first.
    pub fn set_host_running(
        &mut self,
        host: &str,
        live: HashMap<String, LiveSession>,
        read_at: Instant,
        cx: &mut Context<Self>,
    ) {
        self.set_agent_running(host, Agent::Claude, live, read_at, cx);
    }

    /// Takes the statuses of the Claude sessions on `host` that a read found
    /// ahead of its list: only when `live` has the sessions the host's list
    /// has, read since a workspace connected, as a session that started or
    /// ended shows with the list.
    pub fn set_host_statuses(
        &mut self,
        host: &str,
        live: HashMap<String, LiveSession>,
        read_at: Instant,
        cx: &mut Context<Self>,
    ) {
        if self.hosts.get(host).is_some_and(|host| host.lists(&live)) {
            self.set_host_running(host, live, read_at, cx);
        }
    }

    /// [`Self::set_host_running`] for the sessions of `agent`, which the
    /// host's reader reads apart from Claude's.
    pub fn set_agent_running(
        &mut self,
        host: &str,
        agent: Agent,
        live: HashMap<String, LiveSession>,
        read_at: Instant,
        cx: &mut Context<Self>,
    ) {
        // A read that ends after the host's last workspace left, such as
        // the one before stopping a session of a project you closed, would
        // bring back a list nothing keeps current.
        let Some(host_sessions) = self.hosts.get_mut(host) else {
            return;
        };
        if host_sessions.take_read(agent, live, read_at) {
            self.host_generation += 1;
            self.merge();
            cx.notify();
        }
    }

    /// Notes that a read of `agent`'s sessions on `host` failed. A failed
    /// read says nothing about what runs there, so what was read last
    /// stays, unless the agent gives up on it after some failures in a row.
    pub fn note_failed_agent_read(&mut self, host: &str, agent: Agent, cx: &mut Context<Self>) {
        let Some(host_sessions) = self.hosts.get_mut(host) else {
            return;
        };
        if host_sessions.note_failed_read(agent) {
            self.host_generation += 1;
            self.merge();
            cx.notify();
        }
    }

    /// Adds what the ends of the transcripts of sessions running on `host`
    /// showed, and when the transcripts were created.
    pub fn set_host_stats(
        &mut self,
        host: &str,
        stats: HashMap<String, SessionStats>,
        created: HashMap<String, SystemTime>,
        cx: &mut Context<Self>,
    ) {
        let Some(host_sessions) = self.hosts.get_mut(host) else {
            return;
        };
        let mut changed = false;
        for (id, mut stats) in stats {
            if let Some(earlier) = host_sessions.stats.get(&id) {
                keep_earlier_reply(&mut stats, earlier);
            }
            if host_sessions.live.contains_key(&id) && host_sessions.stats.get(&id) != Some(&stats)
            {
                host_sessions.stats.insert(id, stats);
                changed = true;
            }
        }
        for (id, created) in created {
            changed |= host_sessions.created.insert(id, created) != Some(created);
        }
        if changed {
            self.host_generation += 1;
            self.merge();
            cx.notify();
        }
    }

    /// Notes that the workspace `owner` starts reading what runs on `host`
    /// at `now`, unless another one started less than `timeout` ago.
    pub fn start_host_read(
        &mut self,
        host: &str,
        owner: EntityId,
        now: Instant,
        timeout: Duration,
    ) -> bool {
        self.start_agent_read(host, Agent::Claude, owner, now, timeout)
    }

    /// [`Self::start_host_read`] for a read of `agent`'s sessions, which
    /// runs apart from the others.
    pub fn start_agent_read(
        &mut self,
        host: &str,
        agent: Agent,
        owner: EntityId,
        now: Instant,
        timeout: Duration,
    ) -> bool {
        // No connected workspace has the host yet, and what a read finds
        // would be dropped (`set_host_running`).
        let Some(host_sessions) = self.hosts.get_mut(host) else {
            return false;
        };
        let read = host_sessions.reads.entry(agent).or_default();
        if read
            .reading_since
            .is_some_and(|(_, since)| now < since + timeout)
        {
            return false;
        }
        read.reading_since = Some((owner, now));
        true
    }

    /// Ends the read of `owner`, unless another workspace started one
    /// since, after this one took too long.
    pub fn finish_host_read(&mut self, host: &str, owner: EntityId) {
        self.finish_agent_read(host, Agent::Claude, owner);
    }

    pub fn finish_agent_read(&mut self, host: &str, agent: Agent, owner: EntityId) {
        if let Some(read) = self
            .hosts
            .get_mut(host)
            .and_then(|host| host.reads.get_mut(&agent))
            && read
                .reading_since
                .is_some_and(|(reader, _)| reader == owner)
        {
            read.reading_since = None;
        }
    }

    /// Every Claude session running on `host`, once it was read.
    pub fn host_live(&self, host: &str) -> Option<&HashMap<String, LiveSession>> {
        self.agent_live(host, Agent::Claude)
    }

    /// Every session of `agent` running on `host`, once it was read.
    pub fn agent_live(&self, host: &str, agent: Agent) -> Option<&HashMap<String, LiveSession>> {
        self.hosts
            .get(host)?
            .read(agent)
            .filter(|read| read.read_at.is_some())
            .map(|read| &read.live)
    }

    /// When the newest successful read of the Claude sessions on `host`
    /// started.
    pub fn host_read_at(&self, host: &str) -> Option<Instant> {
        self.agent_read_at(host, Agent::Claude)
    }

    pub fn agent_read_at(&self, host: &str, agent: Agent) -> Option<Instant> {
        self.hosts.get(host)?.read(agent)?.read_at
    }

    /// What the ends of the transcripts of sessions running on `host` showed.
    pub fn host_stats(&self, host: &str) -> Option<&HashMap<String, SessionStats>> {
        self.hosts.get(host).map(|host| &host.stats)
    }

    /// Changes whenever what runs on an SSH host, or which workspace reads
    /// it, changes.
    pub fn host_generation(&self) -> u64 {
        self.host_generation
    }

    /// The sessions of SSH folders read on an earlier connection, from the
    /// sidebar's cache. They show, without a running status, while no
    /// workspace is connected to their folder.
    pub fn set_cached_remote_sessions(
        &mut self,
        cached: HashMap<RemoteFolderKey, Vec<ClaudeSession>>,
        cx: &mut Context<Self>,
    ) {
        if self.cached_remote == cached {
            return;
        }
        self.cached_remote = cached;
        self.merge();
        cx.notify();
    }

    /// Replaces what was listed for one SSH folder that no workspace has
    /// open. A folder with no sessions left is forgotten.
    pub fn set_cached_folder_sessions(
        &mut self,
        folder: RemoteFolderKey,
        sessions: Vec<ClaudeSession>,
        cx: &mut Context<Self>,
    ) {
        let changed = if sessions.is_empty() {
            self.cached_remote.remove(&folder).is_some()
        } else {
            self.cached_remote.insert(folder, sessions.clone()) != Some(sessions)
        };
        if changed {
            self.merge();
            cx.notify();
        }
    }

    /// The SSH folders on `host` known from an earlier connection that no
    /// workspace has open now.
    pub fn closed_remote_folders(&self, host: &str) -> Vec<PathBuf> {
        self.cached_remote
            .keys()
            .filter(|folder| {
                folder.0 == host && !self.remote.values().any(|remote| &remote.folder == *folder)
            })
            .map(|folder| folder.1.clone())
            .collect()
    }

    /// Notes that the host listed the sessions of the folder of the workspace
    /// `owner`.
    pub fn set_folder_listed(&mut self, owner: EntityId, cx: &mut Context<Self>) {
        if self.listed.insert(owner) {
            cx.notify();
        }
    }

    /// Whether a workspace connected to this SSH folder has its sessions as
    /// the host lists them, not only as cached from before.
    pub fn has_listed_folder(&self, host: &str, root: &Path) -> bool {
        self.listed.iter().any(|owner| {
            self.remote.get(owner).is_some_and(|remote| {
                remote.connected && remote.folder.0 == host && remote.folder.1 == root
            })
        })
    }

    /// Whether what runs on the SSH host `host` was read since a workspace
    /// last connected to it.
    pub fn has_read_host(&self, host: &str) -> bool {
        self.has_read_agent(host, Agent::Claude)
    }

    /// Whether the sessions of `agent` on the SSH host `host` were read
    /// since a workspace last connected to it.
    pub fn has_read_agent(&self, host: &str, agent: Agent) -> bool {
        self.hosts
            .get(host)
            .and_then(|host| host.read(agent))
            .is_some_and(|read| read.fresh)
    }

    /// The workspace that reads the host of this running remote session.
    pub fn remote_owner(&self, session_id: &str) -> Option<EntityId> {
        self.hosts
            .values()
            .find(|host| host.live.contains_key(session_id))?
            .reader
    }

    pub fn set_remote_history_error(
        &mut self,
        owner: EntityId,
        error: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let changed = match error {
            Some(error) => self.history_errors.insert(owner, error.clone()) != Some(error),
            None => self.history_errors.remove(&owner).is_some(),
        };
        if changed {
            cx.notify();
        }
    }

    /// Why the history of the SSH folder `root` on `host` can't be listed.
    pub fn remote_history_error(&self, host: &str, root: &Path) -> Option<&str> {
        self.history_errors
            .iter()
            .find(|(owner, _)| {
                self.remote
                    .get(owner)
                    .is_some_and(|remote| remote.folder.0 == host && remote.folder.1 == root)
            })
            .map(|(_, error)| error.as_str())
    }

    /// Notes whether `agent` is installed on `host`, `None` for this
    /// machine.
    pub fn set_installed(
        &mut self,
        host: Option<&str>,
        agent: Agent,
        installed: bool,
        cx: &mut Context<Self>,
    ) {
        let key = (host.map(str::to_string), agent);
        let changed = if installed {
            self.installed.insert(key)
        } else {
            self.installed.remove(&key)
        };
        if changed {
            cx.notify();
        }
    }

    /// Whether `agent` runs on `host`, `None` for this machine: Claude
    /// everywhere, the others where the sidebar found them.
    pub fn is_installed(&self, host: Option<&str>, agent: Agent) -> bool {
        !agent.needs_detection() || self.installed.contains(&(host.map(str::to_string), agent))
    }

    /// Every session running on `host`, of any agent, once one was read.
    pub fn host_all_live(&self, host: &str) -> Option<&HashMap<String, LiveSession>> {
        self.hosts
            .get(host)
            .filter(|host| host.reads.values().any(|read| read.read_at.is_some()))
            .map(|host| &host.live)
    }

    pub fn set_forks(&mut self, forks: HashMap<String, Option<String>>, cx: &mut Context<Self>) {
        if self.forks != forks {
            self.forks = forks;
            self.merge();
            cx.notify();
        }
    }

    pub fn remove_remote_sessions(&mut self, owner: EntityId, cx: &mut Context<Self>) {
        self.history_errors.remove(&owner);
        self.listed.remove(&owner);
        let Some(remote) = self.remote.remove(&owner) else {
            return;
        };
        // Nothing keeps a host current without a workspace on it.
        let host = remote.folder.0;
        if self.remote.values().any(|remote| remote.folder.0 == host) {
            // A read the workspace started ends with it.
            for agent in Agent::ALL {
                self.finish_agent_read(&host, agent, owner);
            }
            self.elect_reader(&host);
        } else {
            self.hosts.remove(&host);
        }
        self.host_generation += 1;
        self.merge();
        cx.notify();
    }

    fn merge(&mut self) {
        let mut sessions = self.local_sessions.clone();
        let mut live = self.local_live.clone();
        for host in self.hosts.values() {
            live.extend(
                host.live
                    .iter()
                    .map(|(id, session)| (id.clone(), session.clone())),
            );
        }
        let mut connected: HashSet<RemoteFolderKey> = HashSet::default();
        let mut listed: HashSet<String> =
            sessions.iter().map(|session| session.id.clone()).collect();
        // Windows with the same SSH folder open each read it, and a row the
        // host listed has more to show than one for a running session that
        // isn't listed in another window yet.
        let mut not_listed = Vec::new();
        for remote in self.remote.values() {
            connected.insert(remote.folder.clone());
            let host = self.hosts.get(&remote.folder.0);
            for session in folder_sessions(remote, host) {
                if remote.history.iter().any(|known| known.id == session.id) {
                    if listed.insert(session.id.clone()) {
                        sessions.push(session);
                    }
                } else {
                    not_listed.push(session);
                }
            }
        }
        sessions.extend(
            not_listed
                .into_iter()
                .filter(|session| listed.insert(session.id.clone())),
        );
        for (folder, cached) in &self.cached_remote {
            if !connected.contains(folder) {
                sessions.extend(
                    cached
                        .iter()
                        .filter(|session| listed.insert(session.id.clone()))
                        .cloned(),
                );
            }
        }
        // A session running in a folder no workspace here reads shows under
        // that folder, with the title last read there, if any, and what its
        // transcript shows now.
        let outside = |session: &ClaudeSession| {
            session.host.as_ref().is_some_and(|host| {
                !connected.contains(&(host.clone(), project_folder(&session.cwd)))
            })
        };
        for host in self.hosts.values() {
            for (id, session) in &host.live {
                if session.host.is_none() || !listed.insert(id.clone()) {
                    continue;
                }
                let row = live_session_row(id, session);
                if outside(&row) {
                    sessions.push(row);
                }
            }
        }
        for session in &mut sessions {
            if !outside(session) {
                continue;
            }
            let stats = session
                .host
                .as_ref()
                .and_then(|host| self.hosts.get(host)?.stats.get(&session.id));
            if let Some(stats) = stats {
                session.stats = stats.clone();
                if let Some(title) = &stats.title {
                    session.title = one_line_title(title);
                }
            }
        }
        for session in &mut sessions {
            if let Some(original) = self.forks.get(&session.id) {
                session.forked = true;
                if original.is_some() {
                    session.forked_from = original.clone();
                }
            }
            if let Some(running) = live.get_mut(&session.id) {
                running.wakeup_at = session.stats.wakeup_at.map(from_millis);
            }
        }
        sort_by_creation(&mut sessions);
        self.sessions = sessions;
        self.live = live;
    }

    fn new(claude_dir: PathBuf, cx: &mut Context<Self>) -> Self {
        let projects_dir = claude_dir.join("projects");
        let registry_dir = claude_dir.join("sessions");
        let jobs_dir = claude_dir.join("jobs");
        let (refresh_tx, refresh_rx) = async_channel::unbounded::<Rescan>();
        let mut tasks = Vec::new();

        tasks.push(cx.spawn({
            let projects_dir = projects_dir.clone();
            let registry_dir = registry_dir.clone();
            async move |this, cx| {
                let mut scans = LocalScans {
                    projects_dir: projects_dir.clone(),
                    registry_dir: registry_dir.clone(),
                    jobs_dir: jobs_dir.clone(),
                    kept_dir: terminal::state_dir().join("claude"),
                    turns_dir: turns_dir(),
                    files: HashMap::default(),
                    sessions: Vec::new(),
                    reads_transcripts: true,
                    pi: pi::ScanCache::default(),
                    terminal: terminal::ScanCache::default(),
                };
                let mut rescan = Rescan::Everything;
                loop {
                    scans.reads_transcripts = rescan == Rescan::Everything;
                    // Each agent's scan goes into the store as soon as it is
                    // done, so a long first scan of one doesn't hold up the
                    // list of another.
                    let mut updated = Ok(());
                    for agent in Agent::ALL {
                        let (sessions, live, scanned) = cx
                            .background_spawn(async move {
                                let (sessions, live) = agent.scan_local(&mut scans);
                                (sessions, live, scans)
                            })
                            .await;
                        scans = scanned;
                        updated = this.update(cx, |this, cx| {
                            this.set_local_scan(agent, sessions, live, cx)
                        });
                        if updated.is_err() {
                            break;
                        }
                    }
                    if updated.is_err() {
                        break;
                    }
                    let Ok(next) = refresh_rx.recv().await else {
                        break;
                    };
                    rescan = next;
                    while let Ok(more) = refresh_rx.try_recv() {
                        if more == Rescan::Everything {
                            rescan = more;
                        }
                    }
                }
            }
        }));

        let fs = <dyn Fs>::global(cx);
        let pi_dir = pi::agent_dir();
        // pi's folders are watched once they exist; until then the scan every
        // few seconds below finds them.
        let pi_dirs = [
            pi::session_dir(&pi_dir, pi_session_dir_override()).path,
            pi_dir.join("zed").join("running"),
        ]
        .into_iter()
        .filter(|dir| dir.is_dir());
        // The sidebar records this machine's terminals there as they start,
        // and `zed-term` the ones it keeps, with what their programs tell.
        // The last two tell of the plain Claudes `zed-term` keeps: which it
        // keeps, and how their turns ended, which comes seconds after the
        // registry file said that a turn is over.
        let terminals_dirs: Vec<PathBuf> = ["running", "kept", "status", "claude"]
            .iter()
            .map(|folder| terminal::state_dir().join(folder))
            .chain([turns_dir()])
            .collect();
        if cfg!(unix) {
            for dir in &terminals_dirs {
                std::fs::create_dir_all(dir).log_err();
            }
        }
        let terminals_dir = terminals_dirs.into_iter().filter(|dir| dir.is_dir());
        for dir in [projects_dir].into_iter().chain(pi_dirs).chain(terminals_dir) {
            let fs = fs.clone();
            let refresh_tx = refresh_tx.clone();
            tasks.push(cx.background_spawn(async move {
                let (mut events, _watcher) = fs.watch(&dir, WATCH_LATENCY).await;
                while events.next().await.is_some() {
                    if refresh_tx.send(Rescan::Everything).await.is_err() {
                        break;
                    }
                }
            }));
        }
        // A status changes with one write of a small registry file, so its
        // row follows it at once (300 ms later before 2026-11-12).
        tasks.push(cx.background_spawn({
            let fs = fs.clone();
            let refresh_tx = refresh_tx.clone();
            let executor = cx.background_executor().clone();
            async move {
                let (mut events, _watcher) = fs.watch(&registry_dir, STATUS_WATCH_LATENCY).await;
                while events.next().await.is_some() {
                    if refresh_tx.send(Rescan::Everything).await.is_err() {
                        break;
                    }
                    executor.timer(JOB_FILE_FOLLOWS).await;
                    if refresh_tx.send(Rescan::Everything).await.is_err() {
                        break;
                    }
                }
            }
        }));

        // Registry files are left behind when Claude Code crashes, so recheck
        // whether their processes are still alive every few seconds. Where
        // the watch tells of the transcripts, only every `FULL_SCAN_TICKS`th
        // of these scans looks at them too, for a watch that stopped
        // telling.
        let executor = cx.background_executor().clone();
        tasks.push(cx.background_spawn(async move {
            let mut ticks = 0u32;
            loop {
                executor.timer(Duration::from_secs(5)).await;
                ticks = ticks.wrapping_add(1);
                let rescan = if WATCH_TELLS_OF_TRANSCRIPTS
                    && !ticks.is_multiple_of(FULL_SCAN_TICKS)
                {
                    Rescan::Running
                } else {
                    Rescan::Everything
                };
                if refresh_tx.send(rescan).await.is_err() {
                    break;
                }
            }
        }));

        Self {
            sessions: Vec::new(),
            live: HashMap::default(),
            local_sessions: Vec::new(),
            local_live: HashMap::default(),
            local_scans: HashMap::default(),
            local_collisions: HashSet::default(),
            remote: HashMap::default(),
            hosts: HashMap::default(),
            host_generation: 0,
            cached_remote: HashMap::default(),
            history_errors: HashMap::default(),
            listed: HashSet::default(),
            forks: HashMap::default(),
            installed: HashSet::default(),
            stopping: HashMap::default(),
            loaded: false,
            _tasks: tasks,
        }
    }
}

/// Transcripts grow many times a second while their agents write, so their
/// changes are read together.
const WATCH_LATENCY: Duration = Duration::from_millis(300);
/// How many transcripts a scan with many changed ones reads at a time.
const FIRST_SCAN_THREADS: usize = 8;
/// How long after a registry file changed this machine is scanned.
const STATUS_WATCH_LATENCY: Duration = Duration::from_millis(50);
/// Claude Code writes a background session's job file within milliseconds
/// of its registry file, before or after it, and job files aren't watched,
/// so the scan for a registry change is followed by another.
const JOB_FILE_FOLLOWS: Duration = Duration::from_millis(250);
/// Whether the watch of `~/.claude/projects` tells of a transcript that
/// changed: a watch covers the folders below it on macOS and Windows, and
/// only the folder itself on Linux, where the scan every 5 seconds is what
/// finds the change.
const WATCH_TELLS_OF_TRANSCRIPTS: bool = cfg!(any(target_os = "macos", target_os = "windows"));
/// Every this many of the scans every 5 seconds, so once a minute, reads
/// the transcripts as well.
const FULL_SCAN_TICKS: u32 = 12;

/// What a scan of this machine reads again.
#[derive(Clone, Copy, PartialEq)]
enum Rescan {
    /// A watched file changed, or it is the first scan.
    Everything,
    /// What no watch tells of: which processes still run, their job files
    /// and what the terminals run. The transcripts stay as last read. The
    /// scan every 5 seconds is for these, yet it looked at the size and
    /// time of every transcript too: on the idle Mac mini that was about 30
    /// ms each time, 38 of the 62 samples in which any thread of Zed ran
    /// (10 s sampled on 2026-11-18).
    Running,
}

/// What we know about one `<session-id>.jsonl` file. Session files are
/// What the scans of this machine's session files keep between scans, for
/// every agent ([`Agent::scan_local`]).
pub struct LocalScans {
    projects_dir: PathBuf,
    registry_dir: PathBuf,
    jobs_dir: PathBuf,
    /// Where `zed-term` tells of the plain Claudes it keeps, and where the
    /// sidebar's hooks tell how their turns ended.
    kept_dir: PathBuf,
    turns_dir: PathBuf,
    files: HashMap<PathBuf, FileState>,
    /// What the transcripts told when they were last read.
    sessions: Vec<ClaudeSession>,
    /// Whether this scan reads the transcripts again, see [`Rescan`].
    reads_transcripts: bool,
    pi: pi::ScanCache,
    terminal: terminal::ScanCache,
}

/// The sessions of Claude Code on this machine and the ones that run.
fn scan_claude(scans: &mut LocalScans) -> (Vec<ClaudeSession>, HashMap<String, LiveSession>) {
    if scans.reads_transcripts {
        scans.sessions = scan_projects(&scans.projects_dir, &mut scans.files);
    }
    let mut live = scan_registry(&scans.registry_dir, process_alive);
    mark_kept(&mut live, &read_kept(&scans.kept_dir), parent_of);
    read_job_states(&scans.jobs_dir, &scans.turns_dir, &mut live);
    (scans.sessions.clone(), live)
}

/// The sessions of pi on this machine and the ones that run.
fn scan_pi(scans: &mut LocalScans) -> (Vec<ClaudeSession>, HashMap<String, LiveSession>) {
    let agent_dir = pi::agent_dir();
    let session_dir = pi::session_dir(&agent_dir, pi_session_dir_override());
    pi::scan_local(&agent_dir, &session_dir, &mut scans.pi, process_alive)
}

/// Logs once that a session of `agent` has the id of another agent's.
fn warn_collision(logged: &mut HashSet<String>, agent: Agent, id: &str) {
    if logged.insert(id.to_string()) {
        log::warn!(
            "a {} session has the id {id} of another agent's session",
            agent.label()
        );
    }
}

fn pi_session_dir_override() -> Option<PathBuf> {
    std::env::var_os("PI_CODING_AGENT_SESSION_DIR").map(PathBuf::from)
}

/// append-only, so only the bytes after `scanned_to` are read on change.
#[derive(Default)]
struct FileState {
    len: u64,
    modified: Option<SystemTime>,
    created: Option<SystemTime>,
    scanned_to: u64,
    head: Option<Head>,
    user_title: Option<String>,
    ai_title: Option<String>,
    stats: SessionStats,
    /// File offsets of Claude's latest reply and of the latest input it got
    /// (a prompt or a tool result), to tell whether it is waiting on a tool.
    last_reply_at: u64,
    last_input_at: u64,
    last_reply_tool: Option<String>,
    /// The working directory of the latest record.
    last_cwd: Option<PathBuf>,
    turn: Option<OpenTurn>,
    /// The turns before each message you wrote, by the record it follows,
    /// see `prompt_parent`.
    prompt_parents: HashMap<String, usize>,
}

/// The turn since the latest message Claude got.
struct OpenTurn {
    started_ms: i64,
    output_tokens: u64,
    /// Claude writes each block of a reply on a line of its own, all with
    /// the reply's usage; only the last of them counts.
    last_message: Option<(String, u64)>,
    /// Claude finished its answer; a "turn_duration" record may follow.
    answered: bool,
}

struct Head {
    cwd: PathBuf,
    first_prompt: String,
    interactive: bool,
    git_branch: Option<String>,
    /// A forked session keeps the ids of the messages it copied, so this is
    /// the same for a session and its forks.
    first_message_id: Option<String>,
    /// The session this one was forked from: Claude Code marks each record
    /// a fork copied with it.
    forked_from: Option<String>,
}

fn scan_projects(dir: &Path, files: &mut HashMap<PathBuf, FileState>) -> Vec<ClaudeSession> {
    let mut seen = HashSet::default();
    let mut changed = Vec::new();
    for project in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        for entry in std::fs::read_dir(project.path())
            .into_iter()
            .flatten()
            .flatten()
        {
            let path = entry.path();
            if path.extension().is_none_or(|ext| ext != "jsonl") {
                continue;
            }
            let Ok(metadata) = entry.metadata() else {
                continue;
            };
            let state = files.entry(path.clone()).or_default();
            if state.len != metadata.len() || state.modified != metadata.modified().ok() {
                changed.push((path.clone(), metadata, std::mem::take(state)));
            }
            seen.insert(path);
        }
    }
    files.retain(|path, _| seen.contains(path));
    for (path, state) in scan_changed(changed) {
        files.insert(path, state);
    }

    // A session whose first message also starts an older session is a fork.
    // Transcripts that don't name their original (before Claude Code marked
    // the records a fork copies) are taken as forks of the oldest one.
    let mut first_created: HashMap<&str, (Option<SystemTime>, &Path)> = HashMap::default();
    for (path, state) in files.iter() {
        if let Some(id) = first_message_id(state) {
            let oldest = first_created.entry(id).or_insert((state.created, path));
            if state.created < oldest.0 {
                *oldest = (state.created, path);
            }
        }
    }
    let mut sessions: Vec<_> = files
        .iter()
        .filter_map(|(path, state)| {
            let head = state.head.as_ref().filter(|head| head.interactive)?;
            let title = state
                .user_title
                .as_ref()
                .or(state.ai_title.as_ref())
                .unwrap_or(&head.first_prompt);
            // Claude can move a session into one of the project's worktrees,
            // and its transcript moves along. Resuming it works only there.
            let cwd = state
                .last_cwd
                .as_deref()
                .and_then(worktree_root)
                .filter(|worktree| project_folder(worktree) == project_folder(&head.cwd))
                .unwrap_or_else(|| head.cwd.clone());
            let id = path.file_stem()?.to_string_lossy().into_owned();
            let oldest = first_message_id(state)
                .and_then(|first| first_created.get(first))
                .filter(|(created, _)| *created < state.created);
            let forked_from = head
                .forked_from
                .clone()
                .filter(|original| *original != id)
                .or_else(|| {
                    let (_, original) = oldest?;
                    Some(original.file_stem()?.to_string_lossy().into_owned())
                });
            Some(ClaudeSession {
                id,
                cwd,
                title: one_line_title(title),
                created: state.created.or(state.modified)?,
                modified: state.modified?,
                git_branch: head.git_branch.clone(),
                forked: forked_from.is_some() || oldest.is_some(),
                forked_from,
                stats: SessionStats {
                    activity: current_activity(state),
                    read: true,
                    ..state.stats.clone()
                },
                path: Some(path.clone()),
                host: None,
                agent: Agent::Claude,
            })
        })
        .collect();
    sort_by_creation(&mut sessions);
    sessions
}

/// A tool call Claude made that has no result yet is what it is doing now.
fn current_activity(state: &FileState) -> Activity {
    match &state.last_reply_tool {
        Some(tool) if state.last_reply_at > state.last_input_at => Activity::Tool(tool.clone()),
        _ => Activity::Thinking,
    }
}

/// Large records can push Claude's last reply out of the end of the
/// transcript that is read; what an earlier read found of it still holds.
fn keep_earlier_reply(stats: &mut SessionStats, earlier: &SessionStats) {
    stats.model = stats.model.take().or_else(|| earlier.model.clone());
    stats.context_tokens = stats.context_tokens.or(earlier.context_tokens);
    stats.context_window = stats.context_window.or(earlier.context_window);
    stats.last_reply = stats
        .last_reply
        .take()
        .or_else(|| earlier.last_reply.clone());
}

/// What the end of a transcript tells about its session: the last prompt,
/// model, context size and what Claude is doing. `tail` holds the file's
/// last bytes; counting turns takes the whole file, so they stay 0 unless
/// `tail` is the whole file.
pub fn stats_from_tail(tail: &[u8], whole_file: bool) -> SessionStats {
    let start = if whole_file {
        0
    } else {
        // The first line is cut off.
        tail.iter()
            .position(|&byte| byte == b'\n')
            .map_or(tail.len(), |ix| ix + 1)
    };
    // So is the last one while Claude writes it.
    let end = tail
        .iter()
        .rposition(|&byte| byte == b'\n')
        .map_or(start, |ix| ix.max(start));
    let mut state = FileState::default();
    scan_lines(&tail[start..end], 0, &mut state);
    SessionStats {
        activity: current_activity(&state),
        turns: if whole_file { state.stats.turns } else { 0 },
        title: state.user_title.clone().or(state.ai_title.clone()),
        read: true,
        ..state.stats
    }
}

/// A session title on one line. A session without a title is named after its
/// first prompt, which can be megabytes of pasted text, and the sidebar lays
/// out a title's whole text every frame, though a row shows only the start.
pub fn one_line_title(text: &str) -> String {
    const MAX_TITLE_CHARS: usize = 200;
    let mut title = String::new();
    for word in text.split_whitespace() {
        if !title.is_empty() {
            title.push(' ');
        }
        // A mention's folders say little and can fill a tab's title, as for
        // an image pasted into the message box.
        match word.strip_prefix('@') {
            Some(path) if path.contains('/') => {
                title.push('@');
                title.push_str(path.trim_end_matches('/').rsplit('/').next().unwrap_or(path));
            }
            _ => title.push_str(word),
        }
        if let Some((end, _)) = title.char_indices().nth(MAX_TITLE_CHARS) {
            title.truncate(end);
            break;
        }
    }
    title
}

/// Newest first. Resuming a session touches its file, so the creation time
/// keeps the order stable where the modification time would not.
fn sort_by_creation(sessions: &mut [ClaudeSession]) {
    sessions.sort_by(|a, b| b.created.cmp(&a.created).then_with(|| a.id.cmp(&b.id)));
}

fn first_message_id(state: &FileState) -> Option<&str> {
    state.head.as_ref()?.first_message_id.as_deref()
}

#[derive(Deserialize)]
struct Record {
    #[serde(rename = "type")]
    kind: Option<String>,
    cwd: Option<PathBuf>,
    entrypoint: Option<String>,
    #[serde(rename = "gitBranch")]
    git_branch: Option<String>,
    uuid: Option<String>,
    /// The record this one follows.
    #[serde(rename = "parentUuid")]
    parent_uuid: Option<String>,
    #[serde(rename = "isMeta", default)]
    is_meta: bool,
    #[serde(rename = "isCompactSummary", default)]
    is_compact_summary: bool,
    /// "typed" or "queued" for messages you wrote; context Claude Code
    /// injects has none.
    #[serde(rename = "promptSource")]
    prompt_source: Option<String>,
    timestamp: Option<String>,
    message: Option<Message>,
    /// Untyped, so that another shape of it can't hide the record.
    #[serde(rename = "forkedFrom")]
    forked_from: Option<serde_json::Value>,
}

impl Record {
    /// Whether text that starts with `<` was still written by you, such as
    /// pasted HTML. Older transcripts have no mark, and there such text is
    /// taken as injected context.
    fn written_by_you(&self) -> bool {
        matches!(self.prompt_source.as_deref(), Some("typed" | "queued"))
    }
}

#[derive(Deserialize)]
struct Message {
    content: serde_json::Value,
}

/// Reads the working directory and the first prompt the user typed. A session
/// that starts with a slash command such as a skill uses that command instead,
/// once Claude has replied. Returns `None` while the session has no prompt
/// yet, so it gets read again later.
fn read_head(path: &Path) -> Option<Head> {
    let file = File::open(path).ok()?;
    let mut cwd = None;
    let mut entrypoint = None;
    let mut git_branch = None;
    let mut first_message_id = None;
    let mut forked_from = None;
    let mut typed_prompt = None;
    let mut first_command = None;
    let mut claude_replied = false;
    for line in BufReader::new(file).split(b'\n').take(500) {
        let Ok(record) = serde_json::from_slice::<Record>(&line.ok()?) else {
            continue;
        };
        cwd = cwd.or(record.cwd.clone());
        entrypoint = entrypoint.or(record.entrypoint.clone());
        // Outside a git repository Claude Code records "HEAD".
        git_branch = git_branch.or(record
            .git_branch
            .clone()
            .filter(|branch| !branch.is_empty() && branch != "HEAD"));
        claude_replied |= record.kind.as_deref() == Some("assistant");
        if record.kind.as_deref() == Some("user") {
            first_message_id = first_message_id.or(record.uuid.clone());
        }
        forked_from = forked_from.or_else(|| {
            Some(
                record
                    .forked_from
                    .as_ref()?
                    .get("sessionId")?
                    .as_str()?
                    .to_string(),
            )
        });
        let Some(text) = user_text(&record) else {
            continue;
        };
        if !text.starts_with('<') || record.written_by_you() {
            typed_prompt = Some(text);
            break;
        }
        if first_command.is_none() {
            first_command = slash_command(&text);
        }
    }
    let first_prompt = typed_prompt.or(first_command.filter(|_| claude_replied))?;
    Some(Head {
        cwd: cwd?,
        first_prompt,
        interactive: entrypoint.as_deref() == Some("cli"),
        git_branch,
        first_message_id,
        forked_from,
    })
}

/// Turns `<command-name>/review</command-name><command-args>x</command-args>`
/// into `/review x`.
fn slash_command(text: &str) -> Option<String> {
    let between = |open: &str, close: &str| {
        let start = text.find(open)? + open.len();
        let len = text[start..].find(close)?;
        Some(text[start..start + len].trim())
    };
    let name = between("<command-name>", "</command-name>")?;
    let args = between("<command-args>", "</command-args>").unwrap_or_default();
    Some(format!("{name} {args}").trim().to_string())
}

/// Text of a user message, skipping context Claude Code injects.
fn user_text(record: &Record) -> Option<String> {
    if record.kind.as_deref() != Some("user") || record.is_meta {
        return None;
    }
    claude_index::message_text(&record.message.as_ref()?.content)
}

const CUSTOM_TITLE: usize = 0;
const AGENT_NAME: usize = 1;
const AI_TITLE: usize = 2;
const LAST_PROMPT: usize = 3;
const COST_STATE: usize = 4;
const TYPED_PROMPT: usize = 5;
const REPLY: usize = 6;
const TOOL_RESULT: usize = 7;
/// A message you sent while Claude was still working.
const QUEUED_PROMPT: usize = 8;
/// Such a message that Claude took into the turn it was working on, which
/// gets no user record of its own.
const QUEUED_COMMAND: usize = 9;
/// A request Claude made to the model, with the betas it asked for.
const API_REQUEST: usize = 10;
/// A message from a background task, which starts a turn too.
const SYSTEM_PROMPT: usize = 11;
const TURN_DURATION: usize = 12;
/// The result of a ScheduleWakeup call.
const WAKEUP: usize = 13;

/// The first five and `API_REQUEST` only count at the start of a line, the
/// rest anywhere in it.
static PATTERNS: LazyLock<AhoCorasick> = LazyLock::new(|| {
    AhoCorasick::new([
        r#"{"type":"custom-title""#,
        r#"{"type":"agent-name""#,
        r#"{"type":"ai-title""#,
        r#"{"type":"last-prompt""#,
        r#"{"type":"cost-state""#,
        r#""promptSource":"typed""#,
        r#","message":{"model":""#,
        r#""type":"tool_result""#,
        r#""promptSource":"queued""#,
        r#""type":"queued_command""#,
        r#"{"type":"api-request","#,
        r#""promptSource":"system""#,
        r#""subtype":"turn_duration""#,
        r#""toolUseResult":{"scheduledFor":"#,
    ])
    .expect("valid patterns")
});

/// The context window of the Claude 5 models, and of older ones Claude asks
/// for with the "context-1m" beta.
const LONG_CONTEXT_WINDOW: u64 = 1_000_000;
const CONTEXT_WINDOW: u64 = 200_000;

/// The size of the context window of a request for `model`. The Claude 5
/// models have the long window without the "context-1m" beta, and Claude
/// Code doesn't send it for them.
pub fn context_window(model: &str, long_context_beta: bool) -> u64 {
    const LONG_BY_DEFAULT: [&str; 5] = ["fable", "mythos", "opus-5", "sonnet-5", "haiku-5"];
    if long_context_beta || LONG_BY_DEFAULT.iter().any(|name| model.contains(name)) {
        LONG_CONTEXT_WINDOW
    } else {
        CONTEXT_WINDOW
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ApiRequestRecord {
    query_source: Option<String>,
    params: Option<ApiRequestParams>,
}

#[derive(Deserialize)]
struct ApiRequestParams {
    model: Option<String>,
    #[serde(default)]
    anthropic_beta: Vec<String>,
}

/// What a reply tells about the turn it belongs to.
#[derive(Deserialize)]
struct TurnReply {
    #[serde(rename = "type")]
    kind: Option<String>,
    #[serde(rename = "isSidechain", default)]
    is_sidechain: bool,
    timestamp: Option<String>,
    message: TurnReplyMessage,
}

#[derive(Deserialize)]
struct TurnReplyMessage {
    id: Option<String>,
    stop_reason: Option<String>,
    usage: Option<OutputUsage>,
}

#[derive(Deserialize)]
struct OutputUsage {
    #[serde(default)]
    output_tokens: u64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TurnDurationRecord {
    duration_ms: Option<u64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WakeupRecord {
    tool_use_result: Option<WakeupResult>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WakeupResult {
    scheduled_for: Option<u64>,
}

fn timestamp_ms(timestamp: &str) -> Option<i64> {
    Some(
        chrono::DateTime::parse_from_rfc3339(timestamp)
            .ok()?
            .timestamp_millis(),
    )
}

/// Starts a turn at a message Claude got, given its record.
fn start_turn(record: &Record, state: &mut FileState) {
    if record.kind.as_deref() != Some("user") {
        return;
    }
    if let Some(started_ms) = record.timestamp.as_deref().and_then(timestamp_ms) {
        state.turn = Some(OpenTurn {
            started_ms,
            output_tokens: 0,
            last_message: None,
            answered: false,
        });
    }
}

fn count_reply_in_turn(line: &[u8], state: &mut FileState) {
    let Some(turn) = state.turn.as_mut() else {
        return;
    };
    let Ok(reply) = serde_json::from_slice::<TurnReply>(line) else {
        return;
    };
    if reply.kind.as_deref() != Some("assistant") || reply.is_sidechain {
        return;
    }
    let message = reply.message;
    let output_tokens = message.usage.map_or(0, |usage| usage.output_tokens);
    if let Some(id) = message.id {
        if let Some((last_id, counted)) = &turn.last_message
            && *last_id == id
        {
            turn.output_tokens = turn.output_tokens.saturating_sub(*counted);
        }
        turn.output_tokens += output_tokens;
        turn.last_message = Some((id, output_tokens));
    }
    if message.stop_reason.as_deref() == Some("end_turn")
        && let Some(answered_ms) = reply.timestamp.as_deref().and_then(timestamp_ms)
    {
        turn.answered = true;
        state.stats.last_turn = Some(LastTurn {
            duration_ms: answered_ms.saturating_sub(turn.started_ms).max(0) as u64,
            output_tokens: turn.output_tokens,
        });
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct MetaRecord {
    custom_title: Option<String>,
    agent_name: Option<String>,
    ai_title: Option<String>,
    last_prompt: Option<String>,
    #[serde(rename = "totalCostUSD")]
    total_cost_usd: Option<f64>,
    total_lines_added: Option<u64>,
    total_lines_removed: Option<u64>,
}

#[derive(Deserialize)]
struct ReplyRecord {
    #[serde(rename = "type")]
    kind: Option<String>,
    /// A subagent's.
    #[serde(rename = "isSidechain", default)]
    is_sidechain: bool,
    message: ReplyMessage,
}

#[derive(Deserialize)]
struct ReplyMessage {
    model: Option<String>,
    #[serde(default)]
    content: Vec<serde_json::Value>,
    usage: Option<Usage>,
}

#[derive(Deserialize)]
struct Usage {
    #[serde(default)]
    input_tokens: u64,
    #[serde(default)]
    cache_creation_input_tokens: u64,
    #[serde(default)]
    cache_read_input_tokens: u64,
}

/// Reads the complete lines after `state.scanned_to`. A trailing line
/// without a newline is still being written and is left for the next scan.
fn scan_new_lines(path: &Path, state: &mut FileState) -> std::io::Result<()> {
    let mut file = File::open(path)?;
    file.seek(SeekFrom::Start(state.scanned_to))?;
    let mut chunk = vec![0; 1 << 20];
    let mut pending = Vec::new();
    loop {
        let read = file.read(&mut chunk)?;
        if read == 0 {
            return Ok(());
        }
        pending.extend_from_slice(&chunk[..read]);
        let Some(last_newline) = pending.iter().rposition(|&byte| byte == b'\n') else {
            continue;
        };
        scan_lines(&pending[..last_newline], state.scanned_to, state);
        state.scanned_to += last_newline as u64 + 1;
        pending.drain(..=last_newline);
    }
}

/// Reads what was added to each of these transcripts since its last scan.
/// The first scan after Zed starts reads every transcript from its start,
/// gigabytes on a machine in use for months, so many of them are read
/// several at a time (the MacBook's 1.7 GB took 1.5 s one after another
/// and 0.4 s eight at a time, on the devbox on 2026-11-13).
fn scan_changed(
    changed: Vec<(PathBuf, std::fs::Metadata, FileState)>,
) -> Vec<(PathBuf, FileState)> {
    let scan = |(path, metadata, mut state): (PathBuf, std::fs::Metadata, FileState)| {
        if metadata.len() < state.scanned_to {
            state = FileState::default();
        }
        if state.head.is_none() {
            state.head = read_head(&path);
        }
        // A file that couldn't be read is read again on the next scan.
        if scan_new_lines(&path, &mut state).log_err().is_some() {
            state.len = metadata.len();
            state.modified = metadata.modified().ok();
            state.created = metadata.created().ok();
        }
        (path, state)
    };
    let threads = std::thread::available_parallelism()
        .map_or(1, |threads| threads.get())
        .min(FIRST_SCAN_THREADS)
        .min(changed.len() / 4);
    if threads < 2 {
        return changed.into_iter().map(scan).collect();
    }
    let queue = std::sync::Mutex::new(changed.into_iter());
    std::thread::scope(|scope| {
        let workers: Vec<_> = (0..threads)
            .map(|_| {
                scope.spawn(|| {
                    let mut scanned = Vec::new();
                    loop {
                        let next = queue.lock().ok().and_then(|mut queue| queue.next());
                        let Some(next) = next else {
                            break;
                        };
                        scanned.push(scan(next));
                    }
                    scanned
                })
            })
            .collect();
        workers
            .into_iter()
            .flat_map(|worker| worker.join().unwrap_or_default())
            .collect()
    })
}

/// `lines` holds complete lines starting at file offset `offset`.
fn scan_lines(lines: &[u8], offset: u64, state: &mut FileState) {
    let line_start = |at: usize| {
        lines[..at]
            .iter()
            .rposition(|&b| b == b'\n')
            .map_or(0, |i| i + 1)
    };
    let line_end = |at: usize| {
        lines[at..]
            .iter()
            .position(|&b| b == b'\n')
            .map_or(lines.len(), |len| at + len)
    };
    // Only the last reply in these lines tells the model, the context and
    // what Claude does, so replies are parsed in full only at the end.
    let mut replies = Vec::new();
    let mut typed_text = String::new();
    let mut prompts_at = Vec::new();
    for found in PATTERNS.find_iter(lines) {
        let pattern = found.pattern().as_usize();
        let start = line_start(found.start());
        if (pattern <= COST_STATE || pattern == API_REQUEST) && start != found.start() {
            continue;
        }
        let at = offset + start as u64;
        match pattern {
            CUSTOM_TITLE | AGENT_NAME | AI_TITLE | LAST_PROMPT | COST_STATE => {
                let line = &lines[start..line_end(start)];
                if let Ok(record) = serde_json::from_slice::<MetaRecord>(line) {
                    apply_meta_record(record, state);
                }
            }
            TYPED_PROMPT | QUEUED_PROMPT | QUEUED_COMMAND => {
                let line = &lines[start..line_end(start)];
                let mut turns_before = state.stats.turns;
                let text = if pattern == QUEUED_COMMAND {
                    // Claude Code queues its own notes the same way.
                    let Some(text) = claude_index::queued_text(line) else {
                        continue;
                    };
                    Some(text)
                } else {
                    serde_json::from_slice::<Record>(line)
                        .ok()
                        .and_then(|record| {
                            start_turn(&record, state);
                            if let Some(parent) = prompt_parent(&record) {
                                turns_before = *state
                                    .prompt_parents
                                    .entry(parent.to_string())
                                    .or_insert(turns_before);
                            }
                            user_text(&record)
                        })
                };
                // A message that follows the same record as an earlier one
                // replaced it and the turns since (`prompt_parent`).
                state.stats.turns = turns_before + 1;
                state.last_input_at = state.last_input_at.max(at);
                if let Some(text) = text {
                    // Claude Code writes its "last-prompt" record when the
                    // next turn starts, so until then it names the one before.
                    state.stats.last_prompt = Some(one_line_title(&text));
                    typed_text.push_str(&text);
                    typed_text.push('\n');
                    // Copied once after a scan handed the list out, and
                    // changed in place for the other messages of this read.
                    let prompts = Arc::make_mut(&mut state.stats.prompts);
                    prompts.push(text);
                    prompts_at.push(at);
                    let extra = prompts.len().saturating_sub(MAX_PROMPTS);
                    prompts.drain(..extra);
                }
            }
            TOOL_RESULT => state.last_input_at = state.last_input_at.max(at),
            REPLY => {
                count_reply_in_turn(&lines[start..line_end(start)], state);
                replies.push((start, at));
            }
            SYSTEM_PROMPT => {
                if let Ok(record) = serde_json::from_slice::<Record>(&lines[start..line_end(start)])
                {
                    start_turn(&record, state);
                }
            }
            API_REQUEST => {
                if let Ok(request) =
                    serde_json::from_slice::<ApiRequestRecord>(&lines[start..line_end(start)])
                    && request.query_source.as_deref() == Some("repl_main_thread")
                    && let Some(params) = request.params
                {
                    let long = params
                        .anthropic_beta
                        .iter()
                        .any(|beta| beta.starts_with("context-1m"));
                    state.stats.context_window = Some(context_window(
                        params.model.as_deref().unwrap_or_default(),
                        long,
                    ));
                }
            }
            WAKEUP => {
                if let Ok(record) =
                    serde_json::from_slice::<WakeupRecord>(&lines[start..line_end(start)])
                    && let Some(result) = record.tool_use_result
                {
                    // A call that stopped the wakeups says 0.
                    state.stats.wakeup_at = result.scheduled_for.filter(|&at| at > 0);
                }
            }
            // Claude's own count of the turn's time, written for some turns.
            TURN_DURATION => {
                if state.turn.as_ref().is_some_and(|turn| turn.answered)
                    && let Some(last_turn) = state.stats.last_turn.as_mut()
                    && let Ok(record) =
                        serde_json::from_slice::<TurnDurationRecord>(&lines[start..line_end(start)])
                    && let Some(duration_ms) = record.duration_ms
                {
                    last_turn.duration_ms = duration_ms;
                }
            }
            _ => {}
        }
    }
    if !typed_text.is_empty() {
        state.stats.search_text = format!("{}{typed_text}", state.stats.search_text).into();
    }
    if let Some(cwd) = last_cwd(lines) {
        state.last_cwd = Some(cwd);
    }
    // A tool result can quote a reply, so skip lines that turn out not to be one.
    // The last reply can hold only a tool call; the text is in an earlier one.
    let last_text = replies.iter().rev().find_map(|&(start, at)| {
        let reply = serde_json::from_slice::<ReplyRecord>(&lines[start..line_end(start)]).ok()?;
        if reply.kind.as_deref() != Some("assistant") || reply.is_sidechain {
            return None;
        }
        let text = reply.message.content.iter().rev().find_map(|block| {
            let text = block["text"].as_str()?.trim();
            (block["type"] == "text" && !text.is_empty()).then(|| text.to_string())
        })?;
        Some((at, text))
    });
    match last_text {
        Some((at, text)) => {
            state.stats.last_reply = Some(text.into());
            state.stats.prompts_after_reply = prompts_at
                .iter()
                .filter(|&&prompt_at| prompt_at > at)
                .count();
        }
        None => state.stats.prompts_after_reply += prompts_at.len(),
    }
    for (start, at) in replies.into_iter().rev() {
        let line = &lines[start..line_end(start)];
        let Ok(reply) = serde_json::from_slice::<ReplyRecord>(line) else {
            continue;
        };
        if reply.kind.as_deref() != Some("assistant") {
            continue;
        }
        let message = reply.message;
        if let Some(model) = message.model.filter(|model| !model.starts_with('<')) {
            state.stats.model = Some(model);
        }
        if let Some(usage) = message.usage {
            state.stats.context_tokens = Some(
                usage.input_tokens
                    + usage.cache_creation_input_tokens
                    + usage.cache_read_input_tokens,
            );
        }
        state.last_reply_at = at;
        state.last_reply_tool = message
            .content
            .iter()
            .rev()
            .find(|block| block["type"] == "tool_use")
            .map(|block| tool_summary(block["name"].as_str().unwrap_or_default(), &block["input"]));
        break;
    }
}

fn apply_meta_record(record: MetaRecord, state: &mut FileState) {
    if let Some(title) = record.custom_title.or(record.agent_name) {
        state.user_title = Some(title);
    }
    if let Some(title) = record.ai_title {
        state.ai_title = Some(title);
    }
    // The messages you typed tell the last one better: Claude Code writes
    // this record a turn late, and a fork copies its original's after its
    // own first message. Only what is read of a file without them, such as
    // the end of a long transcript, takes it.
    if let Some(prompt) = record.last_prompt
        && state.stats.turns == 0
    {
        state.stats.last_prompt = Some(one_line_title(&prompt));
    }
    if record.total_cost_usd.is_some() {
        state.stats.cost_usd = record.total_cost_usd;
        state.stats.lines_added = record.total_lines_added;
        state.stats.lines_removed = record.total_lines_removed;
    }
}

/// A short description of a tool call, e.g. "Bash · cargo build" or
/// "Edit · main.rs".
fn tool_summary(name: &str, input: &serde_json::Value) -> String {
    let short_name = name.rsplit("__").next().unwrap_or(name);
    let text = |key: &str| input[key].as_str();
    let detail = match name {
        "Bash" => text("command").map(|command| command.lines().next().unwrap_or_default()),
        // Paths on a Windows host have backslashes.
        "Read" | "Edit" | "Write" | "NotebookEdit" => text("file_path")
            .or(text("notebook_path"))
            .map(|path| path.rsplit(['/', '\\']).next().unwrap_or(path)),
        "Grep" | "Glob" => text("pattern"),
        "WebFetch" => text("url"),
        "WebSearch" => text("query"),
        "Agent" | "Task" => text("description"),
        "Skill" => text("skill"),
        _ => input
            .as_object()
            .and_then(|fields| fields.values().find_map(|value| value.as_str())),
    };
    match detail.map(str::trim).filter(|detail| !detail.is_empty()) {
        Some(detail) => format!(
            "{short_name} · {}",
            detail.chars().take(120).collect::<String>()
        ),
        None => short_name.to_string(),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RegistryEntry {
    pid: u32,
    session_id: String,
    cwd: PathBuf,
    kind: Option<String>,
    entrypoint: Option<String>,
    status: Option<String>,
    waiting_for: Option<String>,
    started_at: Option<u64>,
    status_updated_at: Option<u64>,
    name: Option<String>,
    /// "derived" for a name Claude Code made from the folder, such as
    /// "work-ad", until it names the session after what it is about.
    name_source: Option<String>,
    /// `jobId` in a registry file, `id` in what `claude agents --json` prints.
    #[serde(alias = "id")]
    job_id: Option<String>,
    tmux: Option<String>,
    version: Option<String>,
    /// What `claude agents --json` says about a background session's latest
    /// turn, as its job file does.
    state: Option<String>,
    /// A background process Claude Code keeps ready for the next session,
    /// which its list of sessions claims while it is open. Nobody started a
    /// session in it.
    #[serde(default)]
    spare: bool,
}

fn scan_registry(
    dir: &Path,
    alive: fn(u32, Option<SystemTime>) -> bool,
) -> HashMap<String, LiveSession> {
    let mut entries: Vec<RegistryEntry> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            if path.extension().is_none_or(|ext| ext != "json") {
                return None;
            }
            let entry: RegistryEntry = serde_json::from_slice(&std::fs::read(&path).ok()?).ok()?;
            let named_after_pid = path.file_stem()? == entry.pid.to_string().as_str();
            // `claude -p` also writes "interactive" as its kind; only its
            // entrypoint tells it apart. `claude --bg` writes "bg".
            let interactive = entry
                .kind
                .as_deref()
                .is_none_or(|kind| kind == "interactive" || kind == "bg")
                && entry
                    .entrypoint
                    .as_deref()
                    .is_none_or(|entrypoint| entrypoint == "cli");
            (named_after_pid
                && interactive
                && !entry.spare
                && alive(entry.pid, entry.started_at.map(from_millis)))
            .then_some(entry)
        })
        .collect();
    // If two processes claim the same session, keep the one updated last.
    entries.sort_by_key(|entry| entry.status_updated_at);
    entries
        .into_iter()
        .map(|entry| entry.into_live(None))
        .collect()
}

impl RegistryEntry {
    fn into_live(self, host: Option<String>) -> (String, LiveSession) {
        let status = match self.status.as_deref() {
            Some("busy") => LiveStatus::Working,
            Some("waiting") => match self.waiting_for.as_deref() {
                Some("permission prompt" | "sandbox request") => LiveStatus::NeedsPermission,
                // A dialog of Claude's own, such as the model picker you
                // opened; questions say "input needed".
                Some("dialog open") => LiveStatus::Idle,
                _ => LiveStatus::NeedsInput,
            },
            _ => LiveStatus::Idle,
        };
        let live = LiveSession {
            pid: self.pid,
            status,
            status_since: self.status_updated_at.map(from_millis),
            cwd: self.cwd,
            started_at: self.started_at.map(from_millis),
            host,
            // `claude agents` says "background", the registry file "bg".
            background: matches!(self.kind.as_deref(), Some("background" | "bg")),
            running_command: self.status.as_deref() == Some("shell"),
            name: self.name,
            tmux: self.tmux,
            version: self.version,
            job: self.state.map(|state| JobState {
                state: Some(state),
                ..JobState::default()
            }),
            wakeup_at: None,
            // Older versions of Claude Code don't record it; there it is the
            // start of the session id.
            job_id: self.job_id.unwrap_or_else(|| {
                self.session_id
                    .get(..8)
                    .unwrap_or(&self.session_id)
                    .to_string()
            }),
            agent: Agent::Claude,
            plain: false,
            name_derived: self.name_source.as_deref() == Some("derived"),
            reported: None,
        };
        (self.session_id, live)
    }
}

/// Reads what `claude agents --json` printed on `host`: the sessions
/// running there, in the same shape as the registry files. It calls a
/// session whose turn is over but whose background command still runs busy,
/// so the status comes from the session's registry file, when `registry`
/// (the registry files, one per line) has it.
pub fn parse_running_sessions(
    agents: &[u8],
    registry: &[u8],
    host: &str,
) -> anyhow::Result<HashMap<String, LiveSession>> {
    parse_running(agents, registry, host, true).map(|(live, _)| live)
}

/// The sessions of `earlier_list`, what `claude agents --json` printed at
/// the read before, with what their registry files say now, for a read to
/// show ahead of its own list. None when a background session listed then
/// has no registry file of its process now: it is ending or starting again,
/// and its entry in the list tells what it did then, such as working for
/// one that is being stopped. None also when a background session has no
/// line of its job file, as on a host whose script prints none: how its
/// turn ended then comes from the list alone, and the earlier list's
/// "working" would count a turn that failed as finished.
pub fn parse_early_statuses(
    earlier_list: &[u8],
    registry: &[u8],
    host: &str,
) -> Option<HashMap<String, LiveSession>> {
    let (live, listed_only) = parse_running(earlier_list, registry, host, false).ok()?;
    (!listed_only).then_some(live)
}

/// [`parse_running_sessions`], and whether the list alone tells about a
/// background session: its process has no registry file, or its job file
/// no line. `list_is_newer` when the list was made after the registry
/// files were read, as in one read of a host: an interactive Claude that
/// went on to another conversation in between (`/clear`) is then the
/// session the list names, with what its registry file says of it.
fn parse_running(
    agents: &[u8],
    registry: &[u8],
    host: &str,
    list_is_newer: bool,
) -> anyhow::Result<(HashMap<String, LiveSession>, bool)> {
    let mut listed_only = false;
    let lines = || registry.split(|&byte| byte == b'\n');
    let jobs: HashMap<String, JobState> = lines().filter_map(job_line).collect();
    let turns: HashMap<String, JobState> = lines().filter_map(turn_line).collect();
    let kept: Vec<KeptClaude> = lines().filter_map(kept_line).collect();
    let mut registry: HashMap<String, RegistryEntry> = lines()
        .filter_map(|line| serde_json::from_slice::<RegistryEntry>(line).ok())
        .map(|entry| (entry.session_id.clone(), entry))
        .collect();
    // The host's shell can print something before the list, such as a line
    // from its startup files, which can start with a "[" too.
    // A background session that is being stopped is listed without a pid.
    let entries: Vec<serde_json::Value> = (0..agents.len())
        .filter(|&ix| agents[ix] == b'[' && (ix == 0 || agents[ix - 1] == b'\n'))
        .find_map(|start| serde_json::from_slice(&agents[start..]).ok())
        .ok_or_else(|| {
            anyhow::anyhow!(
                "`claude agents --json` printed no list: {}",
                String::from_utf8_lossy(agents)
                    .trim()
                    .chars()
                    .take(200)
                    .collect::<String>()
            )
        })?;
    let live = entries
        .into_iter()
        .filter_map(|entry| serde_json::from_value::<RegistryEntry>(entry).ok())
        .filter(|entry| {
            entry
                .kind
                .as_deref()
                .is_none_or(|kind| kind == "interactive" || kind == "background")
        })
        .filter_map(|entry| {
            let listed_state = entry.state.clone();
            let mut entry = match registry.remove(&entry.session_id) {
                Some(file) if file.pid == entry.pid => file,
                // Its file was read a moment before the list was made, and
                // names the conversation it showed then. Without this the
                // session was in neither: on 2026-11-26 a plain Claude was
                // missing from a host's list read as it ran `/clear`, and
                // the tab a Stop had closed found no conversation of its
                // keeper to open again for. (A background session stays in
                // the list by its job.)
                _ if list_is_newer
                    && entry.kind.as_deref() != Some("background")
                    && registry.values().any(|file| {
                        file.pid == entry.pid && file.kind.as_deref() == Some("interactive")
                    }) =>
                {
                    let before = registry
                        .iter()
                        .find(|(_, file)| file.pid == entry.pid)
                        .map(|(id, _)| id.clone())?;
                    let mut file = registry.remove(&before)?;
                    file.session_id = entry.session_id.clone();
                    file
                }
                // A `claude -p` run that started after the registry files
                // were read, such as the message box's request for Claude's
                // commands, has no entrypoint to tell it apart, also when no
                // other file was there; a session started then shows from
                // the next read. A new tab would take such a run for its
                // new session.
                _ if entry.kind.as_deref() != Some("background") => return None,
                _ => {
                    listed_only = true;
                    entry
                }
            };
            // `claude -p` also says "interactive"; only the entrypoint in its
            // registry file tells it apart, as on this machine. So is
            // Claude's spare process left out, as on this machine.
            let interactive = entry
                .entrypoint
                .as_deref()
                .is_none_or(|entrypoint| entrypoint == "cli");
            entry.state = entry.state.take().or(listed_state);
            (interactive && !entry.spare).then(|| {
                let (id, mut live) = entry.into_live(Some(host.to_string()));
                // The host checked that this Claude's parent is the keeper.
                if let Some(keeper) = kept
                    .iter()
                    .find(|kept| !live.background && kept.pid == live.pid)
                {
                    live.background = true;
                    live.plain = true;
                    live.job_id = keeper.name.clone();
                    live.job = turns.get(&id).cloned();
                    if live.name_derived {
                        live.name = None;
                    }
                    return (id, live);
                }
                match jobs.get(&live.job_id) {
                    Some(job) => live.job = Some(job.clone()),
                    // How its turn ended is then the list's to tell.
                    None if live.background => listed_only = true,
                    None => {}
                }
                (id, live)
            })
        })
        .collect();
    Ok((live, listed_only))
}

/// A plain Claude that `zed-term` keeps, from its state file
/// `~/.cache/zed-term/claude/<name>` (`key=value` lines, see
/// `crates/zed_term`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeptClaude {
    /// The keeper's name, which `zed-term stop` and `attach` take.
    pub name: String,
    /// Claude's pid, and its keeper's.
    pub pid: u32,
    pub keeper: u32,
}

impl KeptClaude {
    /// From a state file's text.
    fn parse(name: &str, text: &str) -> Option<KeptClaude> {
        let value = |key: &str| {
            text.lines()
                .find_map(|line| line.strip_prefix(key)?.strip_prefix('='))
        };
        Some(KeptClaude {
            name: name.to_string(),
            pid: value("pid")?.parse().ok().filter(|pid| *pid != 0)?,
            keeper: value("keeper")?.parse().ok()?,
        })
    }
}

/// The state files in `dir` on this machine.
fn read_kept(dir: &Path) -> Vec<KeptClaude> {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            // Beside a state file are its lock, the session's environment
            // and files being written.
            if name.contains('.') {
                return None;
            }
            KeptClaude::parse(&name, &std::fs::read_to_string(entry.path()).ok()?)
        })
        .collect()
}

/// Marks the sessions of `live` that `zed-term` keeps: the ones whose
/// process a state file names and that run under that file's keeper, as its
/// child or further down (Claude starts itself again as a child of its
/// process when you turn on Code Mode in its first dialog). The pid alone
/// doesn't tell: a state file stays when its host goes down, and after the
/// boot another Claude can get the pid it names.
fn mark_kept(
    live: &mut HashMap<String, LiveSession>,
    kept: &[KeptClaude],
    parent_of: impl Fn(u32) -> Option<u32>,
) {
    for session in live.values_mut().filter(|session| !session.background) {
        let Some(keeper) = kept.iter().find(|kept| kept.pid == session.pid) else {
            continue;
        };
        let mut above = Some(session.pid);
        for _ in 0..4 {
            if above == Some(keeper.keeper) {
                break;
            }
            above = above.and_then(&parent_of);
        }
        if above == Some(keeper.keeper) {
            session.background = true;
            session.plain = true;
            session.job_id = keeper.name.clone();
            if session.name_derived {
                session.name = None;
            }
        }
    }
}

/// The parent of process `pid` on this machine.
#[cfg_attr(
    not(any(target_os = "linux", target_os = "macos")),
    allow(unused_variables)
)]
fn parent_of(pid: u32) -> Option<u32> {
    #[cfg(target_os = "linux")]
    {
        // The name in parentheses can hold spaces and parentheses.
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let after_name = stat.rsplit_once(") ")?.1;
        after_name.split(' ').nth(1)?.parse().ok()
    }
    #[cfg(target_os = "macos")]
    {
        let pid = i32::try_from(pid).ok()?;
        // SAFETY: proc_pidinfo fills a struct of the size it is given.
        let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of::<libc::proc_bsdinfo>() as i32;
        let read = unsafe {
            libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 0, (&raw mut info).cast(), size)
        };
        (read == size).then_some(info.pbi_ppid)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        // `zed-term` keeps nothing on this machine.
        None
    }
}

/// A line `kept<TAB><name><TAB><pid><TAB><keeper>` that the host's registry
/// script prints for a plain Claude `zed-term` keeps there, once it has
/// checked that the keeper runs and is the parent of that Claude.
fn kept_line(line: &[u8]) -> Option<KeptClaude> {
    let rest = std::str::from_utf8(line.strip_prefix(b"kept\t")?).ok()?;
    let mut fields = rest.split('\t');
    Some(KeptClaude {
        name: fields.next()?.to_string(),
        pid: fields.next()?.parse().ok()?,
        keeper: fields.next()?.parse().ok()?,
    })
}

/// A line `turn<TAB><session id><TAB><fields>` that the host's registry
/// script prints for such a Claude: what the sidebar's hooks wrote about
/// its latest turn, in a job file's fields.
fn turn_line(line: &[u8]) -> Option<(String, JobState)> {
    let rest = line.strip_prefix(b"turn\t")?;
    let tab = rest.iter().position(|&byte| byte == b'\t')?;
    let session_id = std::str::from_utf8(&rest[..tab]).ok()?.to_string();
    let fields: serde_json::Value = serde_json::from_slice(&rest[tab + 1..]).ok()?;
    Some((session_id, JobState::from_json(&fields)))
}

/// A line `job<TAB><job id><TAB><fields>` that the host's registry script
/// prints after a registry file with a job id: the fields of its job file
/// that tell how its latest turn went, as one JSON object.
fn job_line(line: &[u8]) -> Option<(String, JobState)> {
    let rest = line.strip_prefix(b"job\t")?;
    let tab = rest.iter().position(|&byte| byte == b'\t')?;
    let job_id = std::str::from_utf8(&rest[..tab]).ok()?.to_string();
    let fields: serde_json::Value = serde_json::from_slice(&rest[tab + 1..]).ok()?;
    Some((job_id, JobState::from_json(&fields)))
}

/// Reads the job files of the background sessions in `live` on this
/// machine, and for the plain ones `zed-term` keeps what the sidebar's hooks
/// wrote about their latest turn, in the same fields.
fn read_job_states(jobs_dir: &Path, turns_dir: &Path, live: &mut HashMap<String, LiveSession>) {
    for (id, session) in live.iter_mut().filter(|(_, session)| session.background) {
        let path = if session.plain {
            turns_dir.join(id)
        } else {
            jobs_dir.join(&session.job_id).join("state.json")
        };
        if let Some(value) = std::fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
        {
            session.job = Some(JobState::from_json(&value));
        }
    }
}

/// A row for a running session that no history lists, titled with the name
/// Claude Code gave it once it has one.
/// The title of a row made from a running Claude session alone.
fn claude_live_title(id: &str, live: &LiveSession) -> String {
    // Until Claude Code names a background session, its name is its job id,
    // which after `/clear` is the start of the session before. A job keeps
    // the name of its first conversation after `/clear`, such as the prompt
    // it was started with, which names the session before.
    let cleared = live.background && !live.plain && !id.starts_with(&live.job_id);
    live.name
        .as_deref()
        .filter(|name| !id.starts_with(name) && *name != live.job_id && !cleared)
        .map(one_line_title)
        .unwrap_or_default()
}

fn live_session_row(id: &str, live: &LiveSession) -> ClaudeSession {
    let title = live.agent.live_title(id, live);
    ClaudeSession {
        id: id.to_string(),
        cwd: live.cwd.clone(),
        title,
        created: live.started_at.unwrap_or_else(SystemTime::now),
        modified: live.started_at.unwrap_or_else(SystemTime::now),
        git_branch: None,
        forked: false,
        forked_from: None,
        stats: SessionStats {
            status_text: live
                .reported
                .as_ref()
                .and_then(|reported| reported.activity.clone()),
            ..SessionStats::default()
        },
        path: None,
        host: live.host.clone(),
        agent: live.agent,
    }
}

/// The `"cwd"` of the last record in `lines` that has one. Every record
/// Claude Code writes has it, so the search from the end stops early.
fn last_cwd(lines: &[u8]) -> Option<PathBuf> {
    const KEY: &[u8] = br#""cwd":""#;
    let start = lines.windows(KEY.len()).rposition(|window| window == KEY)? + KEY.len() - 1;
    let rest = &lines[start + 1..];
    let mut escaped = false;
    let len = rest.iter().position(|&byte| {
        let end = byte == b'"' && !escaped;
        escaped = byte == b'\\' && !escaped;
        end
    })?;
    serde_json::from_slice::<String>(&lines[start..start + len + 2])
        .ok()
        .map(PathBuf::from)
}

/// The worktree folder Claude made that `cwd` is in, such as
/// `<project>/.claude/worktrees/fix` for `<project>/.claude/worktrees/fix/src`.
pub fn worktree_root(cwd: &Path) -> Option<PathBuf> {
    let path = cwd.to_string_lossy();
    for (marker, separator) in [
        ("/.claude/worktrees/", '/'),
        ("\\.claude\\worktrees\\", '\\'),
    ] {
        if let Some(ix) = path.find(marker) {
            let name_start = ix + marker.len();
            let name_end = path[name_start..]
                .find(separator)
                .map_or(path.len(), |len| name_start + len);
            if name_end == name_start {
                return None;
            }
            return Some(PathBuf::from(&path[..name_end]));
        }
    }
    None
}

/// The project a session belongs to. Claude runs a session it moved into one
/// of its git worktrees in `<project>/.claude/worktrees/<name>`, and it is
/// still the project's. A remote Windows path keeps its backslashes here.
pub fn project_folder(cwd: &Path) -> PathBuf {
    let path = cwd.to_string_lossy();
    for marker in ["/.claude/worktrees/", "\\.claude\\worktrees\\"] {
        if let Some(ix) = path.find(marker) {
            return PathBuf::from(&path[..ix]);
        }
    }
    cwd.to_path_buf()
}

fn from_millis(millis: u64) -> SystemTime {
    SystemTime::UNIX_EPOCH + Duration::from_millis(millis)
}

/// The rows of a workspace's SSH folder: its listed sessions and the ones
/// running there that the list doesn't have yet, with what their transcripts
/// show and the creation times that keep them in place.
fn folder_sessions(remote: &RemoteSessions, host: Option<&HostSessions>) -> Vec<ClaudeSession> {
    let mut sessions = remote.history.clone();
    if let Some(host) = host {
        let folder_live: HashMap<String, LiveSession> = host
            .live
            .iter()
            .filter(|(_, session)| project_folder(&session.cwd) == remote.folder.1)
            .map(|(id, session)| (id.clone(), session.clone()))
            .collect();
        add_new_live_sessions(&mut sessions, &folder_live);
    }
    for session in &mut sessions {
        if let Some(stats) = host.and_then(|host| host.stats.get(&session.id)) {
            session.stats = stats.clone();
            // A running session gets its title from its transcript before
            // the host's list has it, which lists it again only every
            // minute.
            if let Some(title) = &stats.title {
                session.title = one_line_title(title);
            }
        }
        let created = host
            .and_then(|host| host.created.get(&session.id))
            .or_else(|| remote.created.get(&session.id));
        if let Some(created) = created {
            session.created = *created;
        }
    }
    sort_by_creation(&mut sessions);
    sessions
}

/// Adds running sessions that have no prompt yet, so a session you just
/// started shows up right away.
fn add_new_live_sessions(sessions: &mut Vec<ClaudeSession>, live: &HashMap<String, LiveSession>) {
    let known: HashSet<&str> = sessions.iter().map(|session| session.id.as_str()).collect();
    let mut new_sessions: Vec<ClaudeSession> = live
        .iter()
        .filter(|(id, _)| !known.contains(id.as_str()))
        .map(|(id, live)| live_session_row(id, live))
        .collect();
    if new_sessions.is_empty() {
        return;
    }
    sessions.append(&mut new_sessions);
    sort_by_creation(sessions);
}

#[derive(Clone, Debug, PartialEq)]
pub enum TranscriptItem {
    /// A message you typed, or a slash command such as `/review x`.
    You(String),
    Claude(String),
    Tool(ToolCall),
    /// You stopped Claude while it was working.
    Interrupted,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub input: serde_json::Value,
    /// `None` until the tool has returned, and for a call you stopped.
    pub result: Option<ToolResult>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ToolResult {
    pub text: String,
    pub is_error: bool,
}

/// The last `max_items` messages and tool calls of a transcript, oldest
/// first, and how many came before them.
pub fn read_transcript_tail(
    path: &Path,
    max_items: usize,
) -> std::io::Result<(Vec<TranscriptItem>, usize)> {
    let mut items = std::collections::VecDeque::with_capacity(max_items);
    let mut earlier = 0;
    // Where the items of each message you wrote start, by the record it
    // follows, see `prompt_parent`.
    let mut prompt_starts = HashMap::default();
    for line in BufReader::new(File::open(path)?).split(b'\n') {
        let line = line?;
        let Ok(record) = serde_json::from_slice::<Record>(&line) else {
            continue;
        };
        if let Some(parent) = prompt_parent(&record) {
            let pushed = earlier + items.len();
            let start = *prompt_starts.entry(parent.to_string()).or_insert(pushed);
            items.truncate(start.saturating_sub(earlier));
            earlier = earlier.min(start);
        }
        for (id, result) in tool_results(&record) {
            let call = items.iter_mut().rev().find_map(|item| match item {
                TranscriptItem::Tool(call) if call.id == id => Some(call),
                _ => None,
            });
            if let Some(call) = call {
                call.result = Some(result);
            }
        }
        // A message you sent while Claude worked joins the turn as an
        // attachment.
        let queued = claude_index::queued_text(&line).map(TranscriptItem::You);
        for item in transcript_items(&record).into_iter().chain(queued) {
            if items.len() == max_items {
                items.pop_front();
                earlier += 1;
            }
            items.push_back(item);
        }
    }
    Ok((items.into(), earlier))
}

/// The record a message you wrote follows. When you stop Claude before it
/// answers and it puts the message back into its input row, or you go back
/// with /rewind, the transcript keeps what was dropped, and the message you
/// write next follows the same record as the dropped one; Claude no longer
/// shows the dropped one nor the turns after it.
fn prompt_parent(record: &Record) -> Option<&str> {
    (record.kind.as_deref() == Some("user") && record.written_by_you())
        .then_some(record.parent_uuid.as_deref())
        .flatten()
}

fn transcript_items(record: &Record) -> Vec<TranscriptItem> {
    match record.kind.as_deref() {
        // The summary that replaces a compacted conversation reads like a
        // long message from you.
        Some("user") if !record.is_compact_summary => {
            let Some(text) = user_text(record) else {
                return Vec::new();
            };
            // Messages from other sessions, programs and interrupts are
            // marked otherwise or not at all; slash commands carry no mark.
            if record.written_by_you() {
                vec![TranscriptItem::You(text)]
            } else if record.prompt_source.is_none() {
                if text.starts_with("[Request interrupted by user") {
                    return vec![TranscriptItem::Interrupted];
                }
                slash_command(&text)
                    .or_else(|| text.starts_with('/').then(|| text.clone()))
                    .map(TranscriptItem::You)
                    .into_iter()
                    .collect()
            } else {
                Vec::new()
            }
        }
        Some("assistant") => {
            let Some(serde_json::Value::Array(blocks)) =
                record.message.as_ref().map(|message| &message.content)
            else {
                return Vec::new();
            };
            blocks
                .iter()
                .filter_map(|block| match block["type"].as_str()? {
                    "text" => {
                        let text = block["text"].as_str()?.trim();
                        (!text.is_empty()).then(|| TranscriptItem::Claude(text.to_string()))
                    }
                    "tool_use" => Some(TranscriptItem::Tool(ToolCall {
                        id: block["id"].as_str().unwrap_or_default().to_string(),
                        name: block["name"].as_str().unwrap_or_default().to_string(),
                        input: block["input"].clone(),
                        result: None,
                    })),
                    _ => None,
                })
                .collect()
        }
        _ => Vec::new(),
    }
}

/// What the tool calls answered in a user record, by tool call id. A call
/// you stopped gets no result, as the transcript marks the stop separately.
fn tool_results(record: &Record) -> Vec<(String, ToolResult)> {
    if record.kind.as_deref() != Some("user") {
        return Vec::new();
    }
    let Some(serde_json::Value::Array(blocks)) =
        record.message.as_ref().map(|message| &message.content)
    else {
        return Vec::new();
    };
    blocks
        .iter()
        .filter(|block| block["type"] == "tool_result")
        .filter_map(|block| {
            let id = block["tool_use_id"].as_str()?.to_string();
            let text = match &block["content"] {
                serde_json::Value::String(text) => text.clone(),
                serde_json::Value::Array(parts) => parts
                    .iter()
                    .filter_map(|part| part["text"].as_str())
                    .collect::<Vec<_>>()
                    .join("\n"),
                _ => String::new(),
            };
            if text.starts_with("The user doesn't want to proceed with this tool use") {
                return None;
            }
            let is_error = block["is_error"].as_bool().unwrap_or(false);
            Some((id, ToolResult { text, is_error }))
        })
        .collect()
}

/// Asks a running `claude` to quit. It saves the conversation as it goes, so
/// the session can be resumed later.
pub fn stop_session(pid: u32) -> std::io::Result<()> {
    send_signal(pid, libc::SIGTERM)
}

/// Hangs up the shell `pid`, as when its terminal closes.
pub fn hang_up_session(pid: u32) -> std::io::Result<()> {
    send_signal(pid, libc::SIGHUP)
}

/// Ends a `claude` that did not quit when asked.
pub fn kill_session(pid: u32) -> std::io::Result<()> {
    send_signal(pid, libc::SIGKILL)
}

pub fn is_running(pid: u32) -> bool {
    // Signal 0 only checks that the process exists. Pid 0 would mean Zed's
    // own process group.
    pid != 0 && i32::try_from(pid).is_ok_and(|pid| unsafe { libc::kill(pid, 0) } == 0)
}

fn send_signal(pid: u32, signal: libc::c_int) -> std::io::Result<()> {
    // `kill` sends pid 0's signal to Zed's own process group.
    if pid == 0 {
        return Err(std::io::Error::other("a registry file names pid 0"));
    }
    let pid = i32::try_from(pid).map_err(std::io::Error::other)?;
    if unsafe { libc::kill(pid, signal) } == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

/// Registry files are left behind when Claude Code is killed, and the pid can
/// later belong to another program. That program started after the session
/// did, while Claude Code writes `startedAt` once it is running.
#[cfg_attr(not(target_os = "macos"), allow(unused_variables))]
fn process_alive(pid: u32, started_at: Option<SystemTime>) -> bool {
    let Ok(pid) = i32::try_from(pid) else {
        return false;
    };
    if pid == 0 {
        return false;
    }
    // Signal 0 only checks that the process exists.
    if unsafe { libc::kill(pid, 0) } != 0 {
        return false;
    }
    #[cfg(target_os = "macos")]
    if let Some(started_at) = started_at {
        let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of::<libc::proc_bsdinfo>() as i32;
        let read = unsafe {
            libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 0, (&raw mut info).cast(), size)
        };
        if read == size {
            let process_start = SystemTime::UNIX_EPOCH + Duration::from_secs(info.pbi_start_tvsec);
            return process_start <= started_at + Duration::from_secs(1);
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    /// How long the first scan of a folder of transcripts takes, and a scan
    /// right after it. Run with `CLAUDE_PERF_PROJECTS=<folder>` and
    /// `-- --ignored --nocapture perf_first_scan`.
    #[test]
    #[ignore]
    fn perf_first_scan() {
        let Some(dir) = std::env::var_os("CLAUDE_PERF_PROJECTS") else {
            return;
        };
        let mut files = HashMap::default();
        let start = std::time::Instant::now();
        let sessions = scan_projects(Path::new(&dir), &mut files);
        let first = start.elapsed();
        let bytes: u64 = files.values().map(|state: &FileState| state.len).sum();
        let start = std::time::Instant::now();
        scan_projects(Path::new(&dir), &mut files);
        println!(
            "perf_first_scan: {} transcripts, {} MB, {} sessions: first scan {first:?}, next {:?}",
            files.len(),
            bytes >> 20,
            sessions.len(),
            start.elapsed()
        );
        let mut slowest: Vec<(Duration, u64, PathBuf)> = files
            .iter()
            .map(|(path, state)| {
                let start = std::time::Instant::now();
                if std::env::var_os("CLAUDE_PERF_HEAD").is_some() {
                    read_head(path);
                } else {
                    scan_new_lines(path, &mut FileState::default()).ok();
                }
                (start.elapsed(), state.len, path.clone())
            })
            .collect();
        slowest.sort();
        let total: Duration = slowest.iter().map(|(time, ..)| *time).sum();
        println!("perf_first_scan: {total:?} for all, one after another");
        for (time, len, path) in slowest.iter().rev().take(5) {
            println!("perf_first_scan: {time:?} for {} MB, {path:?}", len >> 20);
        }
    }
    use std::io::Write as _;

    fn remote_session(id: &str, host: &str, root: &str) -> ClaudeSession {
        ClaudeSession {
            id: id.to_string(),
            cwd: PathBuf::from(root),
            title: id.to_string(),
            created: SystemTime::UNIX_EPOCH,
            modified: SystemTime::UNIX_EPOCH,
            git_branch: None,
            forked: false,
            forked_from: None,
            stats: SessionStats::default(),
            path: None,
            host: Some(host.to_string()),
            agent: Agent::Claude,
        }
    }

    /// A host no connected workspace has yet isn't read: what a read finds
    /// there would be dropped. Once one has it, one read runs at a time.
    #[test]
    fn a_host_is_read_once_a_connected_workspace_has_it() {
        let mut store = ClaudeSessionStore {
            sessions: Vec::new(),
            live: HashMap::default(),
            local_sessions: Vec::new(),
            local_live: HashMap::default(),
            local_scans: HashMap::default(),
            local_collisions: HashSet::default(),
            remote: HashMap::default(),
            hosts: HashMap::default(),
            host_generation: 0,
            cached_remote: HashMap::default(),
            history_errors: HashMap::default(),
            listed: HashSet::default(),
            forks: HashMap::default(),
            installed: HashSet::default(),
            stopping: HashMap::default(),
            loaded: true,
            _tasks: Vec::new(),
        };
        let now = Instant::now();
        let lease = Duration::from_secs(60);
        let (first, second) = (EntityId::from(1u64), EntityId::from(2u64));
        assert!(!store.start_host_read("pc", first, now, lease));
        store.hosts.entry("pc".to_string()).or_default();
        assert!(store.start_host_read("pc", first, now, lease));
        assert!(!store.start_host_read("pc", second, now, lease));
    }

    /// Joining the lists copies no text of what a session keeps of its
    /// conversation: the store's list shares it with the scan's. Until
    /// 2026-11-18 each join copied up to 100 messages and the last reply of
    /// every session of this machine.
    #[test]
    fn the_joined_list_shares_a_sessions_messages() {
        let mut session = remote_session("typed", "pc", "/work");
        session.host = None;
        session.stats.prompts = vec!["the first message".to_string()].into();
        session.stats.last_reply = Some("the reply".to_string().into());
        let mut store = ClaudeSessionStore {
            sessions: Vec::new(),
            live: HashMap::default(),
            local_sessions: vec![session],
            local_live: HashMap::default(),
            local_scans: HashMap::default(),
            local_collisions: HashSet::default(),
            remote: HashMap::default(),
            hosts: HashMap::default(),
            host_generation: 0,
            cached_remote: HashMap::default(),
            history_errors: HashMap::default(),
            listed: HashSet::default(),
            forks: HashMap::default(),
            installed: HashSet::default(),
            stopping: HashMap::default(),
            loaded: true,
            _tasks: Vec::new(),
        };
        store.merge();
        let kept = |session: &ClaudeSession| {
            (
                session.stats.prompts.as_ptr(),
                session
                    .stats
                    .last_reply
                    .as_ref()
                    .map(|reply| reply.as_ptr()),
            )
        };
        assert_eq!(kept(&store.sessions[0]), kept(&store.local_sessions[0]));
    }

    #[test]
    fn cached_remote_sessions_show_only_while_their_folder_is_not_connected() {
        let folder = ("pc".to_string(), PathBuf::from("/work"));
        let other = ("pc".to_string(), PathBuf::from("/other"));
        let mut store = ClaudeSessionStore {
            sessions: Vec::new(),
            live: HashMap::default(),
            local_sessions: Vec::new(),
            local_live: HashMap::default(),
            local_scans: HashMap::default(),
            local_collisions: HashSet::default(),
            remote: HashMap::default(),
            hosts: HashMap::default(),
            host_generation: 0,
            cached_remote: HashMap::from_iter([
                (folder.clone(), vec![remote_session("old", "pc", "/work")]),
                (other, vec![remote_session("elsewhere", "pc", "/other")]),
            ]),
            history_errors: HashMap::default(),
            listed: HashSet::default(),
            forks: HashMap::default(),
            installed: HashSet::default(),
            stopping: HashMap::default(),
            loaded: true,
            _tasks: Vec::new(),
        };
        store.merge();
        fn ids(store: &ClaudeSessionStore) -> Vec<String> {
            let mut ids: Vec<String> = store.sessions.iter().map(|s| s.id.clone()).collect();
            ids.sort();
            ids
        }
        assert_eq!(ids(&store), ["elsewhere", "old"]);

        store.remote.insert(
            EntityId::from(1u64),
            RemoteSessions {
                folder,
                history: vec![remote_session("fresh", "pc", "/work")],
                created: HashMap::default(),
                connected: true,
            },
        );
        store.merge();
        assert_eq!(ids(&store), ["elsewhere", "fresh"]);

        store.remote.clear();
        store.merge();
        assert_eq!(ids(&store), ["elsewhere", "old"]);
    }

    #[test]
    fn each_host_has_one_reader_while_a_workspace_is_connected() {
        let open = ("pc".to_string(), PathBuf::from("/work"));
        let reading = |folder: &RemoteFolderKey, connected: bool| RemoteSessions {
            folder: folder.clone(),
            history: Vec::new(),
            created: HashMap::default(),
            connected,
        };
        let mut store = ClaudeSessionStore {
            sessions: Vec::new(),
            live: HashMap::default(),
            local_sessions: Vec::new(),
            local_live: HashMap::default(),
            local_scans: HashMap::default(),
            local_collisions: HashSet::default(),
            remote: HashMap::default(),
            hosts: HashMap::default(),
            host_generation: 0,
            cached_remote: HashMap::from_iter([
                (open.clone(), vec![remote_session("a", "pc", "/work")]),
                (
                    ("pc".to_string(), PathBuf::from("/other")),
                    vec![remote_session("b", "pc", "/other")],
                ),
                (
                    ("mac".to_string(), PathBuf::from("/elsewhere")),
                    vec![remote_session("c", "mac", "/elsewhere")],
                ),
            ]),
            history_errors: HashMap::default(),
            listed: HashSet::default(),
            forks: HashMap::default(),
            installed: HashSet::default(),
            stopping: HashMap::default(),
            loaded: true,
            _tasks: Vec::new(),
        };
        assert_eq!(store.host_reader("pc"), None);
        assert_eq!(store.closed_remote_folders("pc").len(), 2);

        let first = EntityId::from(1u64);
        let second = EntityId::from(2u64);
        store.remote.insert(second, reading(&open, true));
        store.joined_host("pc");
        assert_eq!(store.host_reader("pc"), Some(second));
        // The reader stays while it is connected.
        store.remote.insert(first, reading(&open, true));
        store.joined_host("pc");
        assert_eq!(store.host_reader("pc"), Some(second));
        assert_eq!(store.host_reader("mac"), None);
        assert_eq!(store.closed_remote_folders("pc"), [PathBuf::from("/other")]);

        // A workspace whose connection is down can't read the host.
        store.remote.get_mut(&second).unwrap().connected = false;
        store.elect_reader("pc");
        assert_eq!(store.host_reader("pc"), Some(first));
        store.remote.get_mut(&first).unwrap().connected = false;
        store.elect_reader("pc");
        assert_eq!(store.host_reader("pc"), None);
        store.remote.get_mut(&second).unwrap().connected = true;
        store.elect_reader("pc");
        assert_eq!(store.host_reader("pc"), Some(second));
    }

    fn live_session(cwd: &str, status: LiveStatus, since: u64) -> LiveSession {
        LiveSession {
            pid: 1,
            status,
            status_since: Some(SystemTime::UNIX_EPOCH + Duration::from_secs(since)),
            cwd: PathBuf::from(cwd),
            started_at: Some(SystemTime::UNIX_EPOCH),
            host: Some("pc".to_string()),
            background: true,
            name: None,
            running_command: false,
            job_id: "job".to_string(),
            tmux: None,
            version: None,
            job: None,
            wakeup_at: None,
            agent: Agent::Claude,
            plain: false,
            name_derived: false,
            reported: None,
        }
    }

    #[test]
    fn the_newest_read_of_a_host_tells_what_runs() {
        let start = Instant::now();
        let at = |secs: u64| start + Duration::from_secs(secs);
        let mut host = HostSessions::default();
        let both: HashMap<String, LiveSession> = HashMap::from_iter([
            ("a".to_string(), live_session("/work", LiveStatus::Working, 1)),
            ("b".to_string(), live_session("/work", LiveStatus::Working, 1)),
        ]);
        assert!(host.take_read(Agent::Claude, both.clone(), at(10)));
        host.stats
            .insert("b".to_string(), SessionStats::default());

        // A newer read without b ends it, also its stats.
        let only_a: HashMap<String, LiveSession> =
            HashMap::from_iter([("a".to_string(), live_session("/work", LiveStatus::Working, 1))]);
        assert!(host.take_read(Agent::Claude, only_a.clone(), at(20)));
        assert!(!host.live.contains_key("b"));
        assert!(host.stats.is_empty());

        // A read that started earlier but ended later doesn't bring b back.
        assert!(!host.take_read(Agent::Claude, both, at(15)));
        assert!(!host.live.contains_key("b"));
        assert_eq!(host.read(Agent::Claude).unwrap().read_at, Some(at(20)));

        // The same list read again changes nothing, but counts as a read.
        assert!(!host.take_read(Agent::Claude, only_a, at(30)));
        assert_eq!(host.read(Agent::Claude).unwrap().read_at, Some(at(30)));

        // A status that changed later wins over a read that saw it before.
        host.reads
            .get_mut(&Agent::Claude)
            .unwrap()
            .live
            .insert("a".to_string(), live_session("/work", LiveStatus::Idle, 5));
        host.rebuild_live();
        let older_status: HashMap<String, LiveSession> =
            HashMap::from_iter([("a".to_string(), live_session("/work", LiveStatus::Working, 1))]);
        assert!(!host.take_read(Agent::Claude, older_status, at(40)));
        assert_eq!(host.live["a"].status, LiveStatus::Idle);
    }

    #[test]
    fn each_agent_is_read_apart_on_a_host() {
        let start = Instant::now();
        let at = |secs: u64| start + Duration::from_secs(secs);
        let pi_session = |status| LiveSession {
            agent: Agent::Pi,
            ..live_session("/work", status, 1)
        };
        let mut host = HostSessions::default();
        // pi's read comes back first: Claude's hasn't.
        assert!(host.take_read(
            Agent::Pi,
            HashMap::from_iter([("p".to_string(), pi_session(LiveStatus::Working))]),
            at(10),
        ));
        assert!(host.read(Agent::Claude).is_none_or(|read| !read.fresh));
        assert!(host.live.contains_key("p"));

        assert!(host.take_read(
            Agent::Claude,
            HashMap::from_iter([("c".to_string(), live_session("/work", LiveStatus::Working, 1))]),
            at(5),
        ));
        host.stats.insert("c".to_string(), SessionStats::default());
        // A pi read that started later doesn't make Claude's look old, nor
        // drop Claude's stats.
        assert!(host.take_read(Agent::Pi, HashMap::default(), at(20)));
        assert!(host.live.contains_key("c"));
        assert!(!host.live.contains_key("p"));
        assert!(host.stats.contains_key("c"));

        // Claude's sessions stay as last read however often a read fails.
        for _ in 0..10 {
            assert!(!host.note_failed_read(Agent::Claude));
        }
        assert!(host.live.contains_key("c"));
        // pi's stop counting as running after three.
        host.take_read(
            Agent::Pi,
            HashMap::from_iter([("p".to_string(), pi_session(LiveStatus::Idle))]),
            at(30),
        );
        assert!(!host.note_failed_read(Agent::Pi));
        assert!(!host.note_failed_read(Agent::Pi));
        assert!(host.note_failed_read(Agent::Pi));
        assert!(!host.live.contains_key("p"));

        // An id both use stays with Claude.
        host.take_read(
            Agent::Pi,
            HashMap::from_iter([("c".to_string(), pi_session(LiveStatus::Idle))]),
            at(40),
        );
        assert_eq!(host.live["c"].agent, Agent::Claude);
    }

    /// The statuses a read finds ahead of its list count only for the
    /// sessions the host's list has: a session that started or ended shows
    /// with the list.
    #[test]
    fn early_statuses_need_the_sessions_the_host_lists() {
        let mut host = HostSessions::default();
        let session = |status| live_session("/work", status, 1);
        let both: HashMap<String, LiveSession> = HashMap::from_iter([
            ("a".to_string(), session(LiveStatus::Working)),
            ("b".to_string(), session(LiveStatus::Working)),
        ]);
        // Nothing was read yet.
        assert!(!host.lists(&both));
        host.take_read(Agent::Claude, both.clone(), Instant::now());
        let mut idle = both.clone();
        idle.insert("a".to_string(), session(LiveStatus::Idle));
        assert!(host.lists(&idle));
        let mut ended = both.clone();
        ended.remove("b");
        assert!(!host.lists(&ended));
        let mut started = both.clone();
        started.insert("c".to_string(), session(LiveStatus::Idle));
        assert!(!host.lists(&started));
        let mut other = both;
        other.remove("b");
        other.insert("c".to_string(), session(LiveStatus::Idle));
        assert!(!host.lists(&other));
        // A list from before the connection dropped.
        host.reads.get_mut(&Agent::Claude).unwrap().fresh = false;
        assert!(!host.lists(&idle));
    }

    #[test]
    fn closing_a_workspace_does_not_bring_an_old_list_back() {
        let folder = ("pc".to_string(), PathBuf::from("/work"));
        let reading = || RemoteSessions {
            folder: folder.clone(),
            history: Vec::new(),
            created: HashMap::default(),
            connected: true,
        };
        let mut store = ClaudeSessionStore {
            sessions: Vec::new(),
            live: HashMap::default(),
            local_sessions: Vec::new(),
            local_live: HashMap::default(),
            local_scans: HashMap::default(),
            local_collisions: HashSet::default(),
            remote: HashMap::from_iter([
                (EntityId::from(1u64), reading()),
                (EntityId::from(2u64), reading()),
            ]),
            hosts: HashMap::default(),
            host_generation: 0,
            cached_remote: HashMap::default(),
            history_errors: HashMap::default(),
            listed: HashSet::default(),
            forks: HashMap::default(),
            installed: HashSet::default(),
            stopping: HashMap::default(),
            loaded: true,
            _tasks: Vec::new(),
        };
        store.joined_host("pc");
        let start = Instant::now();
        let host = store.hosts.get_mut("pc").unwrap();
        host.take_read(
            Agent::Claude,
            HashMap::from_iter([("a".to_string(), live_session("/work", LiveStatus::Working, 1))]),
            start,
        );
        host.take_read(Agent::Claude, HashMap::default(), start + Duration::from_secs(5));
        store.merge();
        assert!(store.live("a").is_none());

        store.remote.remove(&EntityId::from(1u64));
        store.elect_reader("pc");
        store.merge();
        assert!(store.live("a").is_none());
        assert_eq!(store.host_reader("pc"), Some(EntityId::from(2u64)));
    }

    #[test]
    fn running_sessions_keep_their_tmux_pane() {
        let agents = br#"[{"pid":7,"id":"aaaaaaaa","sessionId":"aaaaaaaa-1","cwd":"/app","kind":"interactive","status":"idle"},{"pid":8,"id":"bbbbbbbb","sessionId":"bbbbbbbb-1","cwd":"/app","kind":"background","status":"idle"}]"#;
        let registry = br#"{"pid":7,"sessionId":"aaaaaaaa-1","cwd":"/app","kind":"interactive","entrypoint":"cli","tmux":"app:@6.%6"}
{"pid":8,"sessionId":"bbbbbbbb-1","cwd":"/app","kind":"bg","entrypoint":"cli","jobId":"bbbbbbbb"}"#;
        let live = parse_running_sessions(agents, registry, "devbox").unwrap();
        assert_eq!(live["aaaaaaaa-1"].tmux.as_deref(), Some("app:@6.%6"));
        assert!(!live["aaaaaaaa-1"].background);
        assert_eq!(live["bbbbbbbb-1"].tmux, None);
        assert!(live["bbbbbbbb-1"].background);
    }

    #[test]
    fn running_sessions_of_unread_folders_show_once() {
        // A job's id is the start of the session id it started with.
        let live = |id: &str, cwd: &str, name: Option<&str>, since: u64| LiveSession {
            pid: 1,
            status: LiveStatus::Working,
            status_since: Some(SystemTime::UNIX_EPOCH + Duration::from_secs(since)),
            cwd: PathBuf::from(cwd),
            started_at: Some(SystemTime::UNIX_EPOCH),
            host: Some("pc".to_string()),
            background: true,
            name: name.map(str::to_string),
            running_command: false,
            job_id: id.chars().take(3).collect(),
            tmux: None,
            version: None,
            job: None,
            wakeup_at: None,
            agent: Agent::Claude,
            plain: false,
            name_derived: false,
            reported: None,
        };
        let host_live: HashMap<String, LiveSession> = [
            ("own".to_string(), live("own", "/work", None, 1)),
            (
                "cached".to_string(),
                live("cached", "/other", Some("cached name"), 1),
            ),
            (
                "named".to_string(),
                live(
                    "named",
                    "/new/.claude/worktrees/fix",
                    Some("fix the build"),
                    1,
                ),
            ),
            (
                "nameless".to_string(),
                live("nameless", "/new", Some("namele"), 1),
            ),
        ]
        .into_iter()
        .collect();
        let mut stats = HashMap::default();
        stats.insert(
            "cached".to_string(),
            SessionStats {
                turns: 7,
                ..SessionStats::default()
            },
        );
        let mut store = ClaudeSessionStore {
            sessions: Vec::new(),
            live: HashMap::default(),
            local_sessions: Vec::new(),
            local_live: HashMap::default(),
            local_scans: HashMap::default(),
            local_collisions: HashSet::default(),
            remote: HashMap::default(),
            hosts: HashMap::default(),
            host_generation: 0,
            cached_remote: HashMap::from_iter([(
                ("pc".to_string(), PathBuf::from("/other")),
                vec![remote_session("cached", "pc", "/other")],
            )]),
            history_errors: HashMap::default(),
            listed: HashSet::default(),
            forks: HashMap::default(),
            installed: HashSet::default(),
            stopping: HashMap::default(),
            loaded: true,
            _tasks: Vec::new(),
        };
        // Two workspaces on the host. The host's list is the later read.
        let mut later = host_live;
        later.insert("own".to_string(), live("own", "/work", None, 5));
        store.hosts.insert(
            "pc".to_string(),
            HostSessions {
                stats,
                reader: Some(EntityId::from(1u64)),
                ..HostSessions::read_by_claude(later, Instant::now())
            },
        );
        store.remote.insert(
            EntityId::from(1u64),
            RemoteSessions {
                folder: ("pc".to_string(), PathBuf::from("/work")),
                history: vec![remote_session("own", "pc", "/work")],
                created: HashMap::default(),
                connected: true,
            },
        );
        store.remote.insert(
            EntityId::from(2u64),
            RemoteSessions {
                folder: ("pc".to_string(), PathBuf::from("/elsewhere")),
                history: Vec::new(),
                created: HashMap::default(),
                connected: true,
            },
        );
        store.merge();

        let mut rows: Vec<(String, String, String)> = store
            .sessions
            .iter()
            .map(|session| {
                (
                    session.id.clone(),
                    session.title.clone(),
                    session.cwd.display().to_string(),
                )
            })
            .collect();
        rows.sort();
        assert_eq!(
            rows,
            [
                ("cached".into(), "cached".into(), "/other".into()),
                (
                    "named".into(),
                    "fix the build".into(),
                    "/new/.claude/worktrees/fix".into()
                ),
                ("nameless".into(), "".into(), "/new".into()),
                ("own".into(), "own".into(), "/work".into()),
            ]
        );
        let cached = store.sessions.iter().find(|s| s.id == "cached").unwrap();
        assert_eq!(cached.stats.turns, 7);
        assert_eq!(
            store.live("own").and_then(|live| live.status_since),
            Some(SystemTime::UNIX_EPOCH + Duration::from_secs(5))
        );
    }

    #[test]
    fn same_folder_in_two_windows_lists_its_sessions_once() {
        let folder = ("pc".to_string(), PathBuf::from("/work"));
        let read = || RemoteSessions {
            folder: folder.clone(),
            history: vec![remote_session("s1", "pc", "/work")],
            created: HashMap::default(),
            connected: true,
        };
        let mut store = ClaudeSessionStore {
            sessions: Vec::new(),
            live: HashMap::default(),
            local_sessions: Vec::new(),
            local_live: HashMap::default(),
            local_scans: HashMap::default(),
            local_collisions: HashSet::default(),
            remote: HashMap::from_iter([
                (EntityId::from(1u64), read()),
                (EntityId::from(2u64), read()),
            ]),
            hosts: HashMap::default(),
            host_generation: 0,
            cached_remote: HashMap::from_iter([(
                folder.clone(),
                vec![remote_session("s1", "pc", "/work")],
            )]),
            history_errors: HashMap::default(),
            listed: HashSet::default(),
            forks: HashMap::default(),
            installed: HashSet::default(),
            stopping: HashMap::default(),
            loaded: true,
            _tasks: Vec::new(),
        };
        store.merge();
        assert_eq!(store.sessions.len(), 1);
    }

    #[test]
    fn finds_worktree_folders() {
        assert_eq!(
            worktree_root(Path::new("/home/me/app/.claude/worktrees/fix/packages/src")),
            Some(PathBuf::from("/home/me/app/.claude/worktrees/fix"))
        );
        assert_eq!(
            worktree_root(Path::new("/home/me/app/.claude/worktrees/fix")),
            Some(PathBuf::from("/home/me/app/.claude/worktrees/fix"))
        );
        assert_eq!(
            worktree_root(Path::new(r"C:\Users\me\app\.claude\worktrees\fix\src")),
            Some(PathBuf::from(r"C:\Users\me\app\.claude\worktrees\fix"))
        );
        assert_eq!(worktree_root(Path::new("/home/me/app")), None);
        assert_eq!(
            worktree_root(Path::new("/home/me/app/.claude/worktrees/")),
            None
        );
    }

    #[test]
    fn a_session_moved_into_a_worktree_resumes_there() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("-work-app--claude-worktrees-fix");
        std::fs::create_dir(&project).unwrap();
        let moved = r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"x","content":"ok"}]},"cwd":"/work/app/.claude/worktrees/fix/src","entrypoint":"cli"}"#;
        let elsewhere = r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"y","content":"ok"}]},"cwd":"/other/.claude/worktrees/x","entrypoint":"cli"}"#;
        write_lines(&project.join("moved.jsonl"), &[PROMPT, moved]);
        write_lines(&project.join("stayed.jsonl"), &[PROMPT, elsewhere]);
        let sessions = scan_projects(dir.path(), &mut HashMap::default());
        let cwd_of = |id: &str| {
            sessions
                .iter()
                .find(|session| session.id == id)
                .map(|session| session.cwd.clone())
        };
        assert_eq!(
            cwd_of("moved"),
            Some(PathBuf::from("/work/app/.claude/worktrees/fix"))
        );
        assert_eq!(cwd_of("stayed"), Some(PathBuf::from("/work/app")));
        assert_eq!(
            last_cwd(br#"{"cwd":"/a \"b\" c","x":1}"#),
            Some(PathBuf::from(r#"/a "b" c"#))
        );
    }

    #[test]
    fn a_background_command_is_not_idle_time() {
        let json =
            br#"[{"pid":7,"cwd":"/work","kind":"background","sessionId":"s1","status":"busy"}]"#;
        let registry = br#"{"pid":7,"sessionId":"s1","cwd":"/work","kind":"bg","status":"shell"}"#;
        let live = parse_running_sessions(json, registry, "devbox").unwrap();
        assert_eq!(live["s1"].status, LiveStatus::Idle);
        assert!(live["s1"].running_command);
        assert!(!is_running(0));
        assert!(stop_session(0).is_err());
    }

    #[test]
    fn finds_the_project_of_a_session() {
        assert_eq!(
            project_folder(Path::new("/home/me/app/.claude/worktrees/provider-plan")),
            PathBuf::from("/home/me/app")
        );
        assert_eq!(
            project_folder(Path::new("/home/me/app/.claude/worktrees/fix/sub")),
            PathBuf::from("/home/me/app")
        );
        assert_eq!(
            project_folder(Path::new(r"C:\Users\me\app\.claude\worktrees\fix")),
            PathBuf::from(r"C:\Users\me\app")
        );
        assert_eq!(
            project_folder(Path::new("/home/me/app")),
            PathBuf::from("/home/me/app")
        );
        assert_eq!(
            project_folder(Path::new("/home/me/app/.claude")),
            PathBuf::from("/home/me/app/.claude")
        );
    }

    fn write_lines(path: &Path, lines: &[&str]) {
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .unwrap();
        for line in lines {
            writeln!(file, "{line}").unwrap();
        }
    }

    const PROMPT: &str = r#"{"type":"user","message":{"role":"user","content":"fix the   build"},"cwd":"/work/app","entrypoint":"cli","sessionId":"s1"}"#;

    #[test]
    fn titles_are_one_short_line() {
        assert_eq!(one_line_title("  fix the\n\n build  "), "fix the build");
        assert_eq!(one_line_title(""), "");
        let pasted = format!(
            "{{\"name\":\"WindowServer\"}} {}",
            "崩溃 log\n".repeat(100_000)
        );
        let title = one_line_title(&pasted);
        assert_eq!(title.chars().count(), 200);
        assert!(title.starts_with("{\"name\":\"WindowServer\"} 崩溃 log 崩溃"));
        assert_eq!(one_line_title(&"x".repeat(1000)).len(), 200);
        assert_eq!(
            one_line_title("the text in @/var/folders/5d/T/zed-uploads/image-1-0.png please"),
            "the text in @image-1-0.png please"
        );
    }

    #[test]
    fn reads_titles_in_priority_order() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("-work-app");
        std::fs::create_dir(&project).unwrap();
        let path = project.join("s1.jsonl");
        let mut files = HashMap::default();

        write_lines(
            &path,
            &[
                r#"{"type":"mode","mode":"normal"}"#,
                r#"{"type":"user","isMeta":true,"message":{"role":"user","content":"Caveat"},"cwd":"/work/app","entrypoint":"cli"}"#,
                r#"{"type":"user","message":{"role":"user","content":"<command-name>/model</command-name>"},"cwd":"/work/app","entrypoint":"cli"}"#,
                PROMPT,
            ],
        );
        let sessions = scan_projects(dir.path(), &mut files);
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].id, "s1");
        assert_eq!(sessions[0].cwd, PathBuf::from("/work/app"));
        assert_eq!(sessions[0].title, "fix the build");

        write_lines(
            &path,
            &[r#"{"type":"ai-title","aiTitle":"Fix build","sessionId":"s1"}"#],
        );
        assert_eq!(scan_projects(dir.path(), &mut files)[0].title, "Fix build");

        write_lines(
            &path,
            &[
                r#"{"type":"agent-name","agentName":"My name","sessionId":"s1"}"#,
                r#"{"type":"ai-title","aiTitle":"Later title","sessionId":"s1"}"#,
            ],
        );
        assert_eq!(scan_projects(dir.path(), &mut files)[0].title, "My name");
    }

    #[test]
    fn waits_for_incomplete_lines() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("-work-app");
        std::fs::create_dir(&project).unwrap();
        let path = project.join("s1.jsonl");
        let mut files = HashMap::default();

        write_lines(&path, &[PROMPT]);
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        write!(file, r#"{{"type":"ai-title","aiTi"#).unwrap();
        assert_eq!(
            scan_projects(dir.path(), &mut files)[0].title,
            "fix the build"
        );

        writeln!(file, r#"tle":"Done","sessionId":"s1"}}"#).unwrap();
        assert_eq!(scan_projects(dir.path(), &mut files)[0].title, "Done");
    }

    #[test]
    fn skips_non_interactive_and_empty_sessions() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("-work-app");
        std::fs::create_dir(&project).unwrap();
        write_lines(
            &project.join("sdk.jsonl"),
            &[&PROMPT.replace(r#""cli""#, r#""sdk-cli""#)],
        );
        write_lines(
            &project.join("empty.jsonl"),
            &[r#"{"type":"ai-title","aiTitle":"Nothing","sessionId":"empty"}"#],
        );
        assert!(scan_projects(dir.path(), &mut HashMap::default()).is_empty());
    }

    /// The scan every 5 seconds is for what no watch tells of, so it reads
    /// the registry files and leaves the transcripts as they were read.
    #[test]
    fn a_scan_for_what_runs_leaves_the_transcripts_as_read() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("projects").join("-work-app");
        let registry = dir.path().join("sessions");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(&registry).unwrap();
        write_lines(&project.join("first.jsonl"), &[PROMPT]);
        let mut scans = LocalScans {
            projects_dir: dir.path().join("projects"),
            registry_dir: registry.clone(),
            jobs_dir: dir.path().join("jobs"),
            kept_dir: dir.path().join("kept"),
            turns_dir: dir.path().join("turns"),
            files: HashMap::default(),
            sessions: Vec::new(),
            reads_transcripts: true,
            pi: pi::ScanCache::default(),
            terminal: terminal::ScanCache::default(),
        };
        let (sessions, live) = scan_claude(&mut scans);
        assert_eq!(sessions.len(), 1);
        assert!(live.is_empty());

        // A transcript and a process that came since: only the process is
        // found, as the transcript's own change brings a full scan.
        write_lines(&project.join("second.jsonl"), &[PROMPT]);
        let pid = std::process::id();
        std::fs::write(
            registry.join(format!("{pid}.json")),
            format!(
                r#"{{"pid":{pid},"sessionId":"second","cwd":"/work/app","kind":"interactive","entrypoint":"cli"}}"#
            ),
        )
        .unwrap();
        scans.reads_transcripts = false;
        let (sessions, live) = scan_claude(&mut scans);
        assert_eq!(sessions.len(), 1);
        assert!(live.contains_key("second"));

        scans.reads_transcripts = true;
        assert_eq!(scan_claude(&mut scans).0.len(), 2);
    }

    #[test]
    fn uses_slash_command_when_claude_replied() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("-work-app");
        std::fs::create_dir(&project).unwrap();
        let command = |name: &str, args: &str| {
            format!(
                r#"{{"type":"user","message":{{"role":"user","content":"<command-message>x</command-message>\n<command-name>{name}</command-name>\n<command-args>{args}</command-args>"}},"cwd":"/work/app","entrypoint":"cli"}}"#
            )
        };
        write_lines(
            &project.join("skill.jsonl"),
            &[
                &command("/review", "the diff"),
                r#"{"type":"user","isMeta":true,"message":{"role":"user","content":"skill body"},"cwd":"/work/app","entrypoint":"cli"}"#,
                r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"ok"}]},"cwd":"/work/app","entrypoint":"cli"}"#,
            ],
        );
        write_lines(&project.join("model.jsonl"), &[&command("/model", "")]);
        // A typed prompt can start with a path.
        write_lines(
            &project.join("path.jsonl"),
            &[
                r#"{"type":"user","message":{"role":"user","content":"/tmp/log.txt why"},"cwd":"/work/app","entrypoint":"cli"}"#,
            ],
        );

        let mut titles: Vec<String> = scan_projects(dir.path(), &mut HashMap::default())
            .into_iter()
            .map(|session| session.title)
            .collect();
        titles.sort();
        assert_eq!(titles, ["/review the diff", "/tmp/log.txt why"]);
    }

    #[test]
    fn maps_registry_status() {
        let dir = tempfile::tempdir().unwrap();
        let pid = std::process::id();
        let entry = |status: &str| {
            format!(
                r#"{{"pid":{pid},"sessionId":"s1","cwd":"/work/app",{status}"statusUpdatedAt":1}}"#
            )
        };
        let path = dir.path().join(format!("{pid}.json"));
        let alive = |pid, _| pid == std::process::id();
        let status_of = |json: String| {
            std::fs::write(&path, json).unwrap();
            scan_registry(dir.path(), alive)
                .get("s1")
                .map(|live| live.status)
        };

        assert_eq!(
            status_of(entry(r#""status":"busy","#)),
            Some(LiveStatus::Working)
        );
        assert_eq!(
            status_of(entry(r#""status":"idle","#)),
            Some(LiveStatus::Idle)
        );
        assert_eq!(
            status_of(entry(
                r#""status":"waiting","waitingFor":"permission prompt","#
            )),
            Some(LiveStatus::NeedsPermission)
        );
        assert_eq!(
            status_of(entry(r#""status":"waiting","waitingFor":"input needed","#)),
            Some(LiveStatus::NeedsInput)
        );
        assert_eq!(
            status_of(entry(r#""status":"waiting","waitingFor":"dialog open","#)),
            Some(LiveStatus::Idle)
        );
        assert_eq!(
            status_of(entry(
                r#""kind":"interactive","entrypoint":"cli","status":"busy","#
            )),
            Some(LiveStatus::Working)
        );
        assert_eq!(
            status_of(entry(
                r#""kind":"interactive","entrypoint":"sdk-cli","status":"busy","#
            )),
            None
        );

        // A background session runs without a terminal, and `claude attach`
        // takes the job id it started with.
        std::fs::write(
            &path,
            entry(r#""kind":"bg","entrypoint":"cli","status":"idle","jobId":"2f84d5e1","#),
        )
        .unwrap();
        let live = scan_registry(dir.path(), alive);
        assert!(live["s1"].background);
        assert_eq!(live["s1"].job_id, "2f84d5e1");
        assert_eq!(live["s1"].local_pid(), Some(pid));
        assert_eq!(live["s1"].terminal_pid(), None);

        // A file that doesn't match its pid, or whose process is gone, is ignored.
        std::fs::remove_file(&path).unwrap();
        std::fs::write(dir.path().join("1.json"), entry(r#""status":"busy","#)).unwrap();
        assert!(scan_registry(dir.path(), alive).is_empty());
    }

    #[test]
    fn parses_running_sessions_of_a_host() {
        let json = br#"[
            {"pid":16704,"cwd":"C:\\Users\\me\\app","kind":"interactive","startedAt":1791184623632,"sessionId":"s1","name":"app-ed","status":"busy"},
            {"pid":17000,"id":"2f84d5e1","cwd":"C:\\Users\\me\\app","kind":"background","sessionId":"s2","status":"idle"},
            {"id":"3fcf6cd1","cwd":"C:\\Users\\me\\app","kind":"background","sessionId":"s3","state":"stopped"}
        ]"#;
        // An interactive session counts once its registry file is read too.
        assert!(
            !parse_running_sessions(json, b"", "me@pc")
                .unwrap()
                .contains_key("s1")
        );
        let s1_file = br#"{"pid":16704,"cwd":"C:\\Users\\me\\app","kind":"interactive","entrypoint":"cli","startedAt":1791184623632,"sessionId":"s1","name":"app-ed","status":"busy"}"#;
        let live = parse_running_sessions(json, s1_file, "me@pc").unwrap();
        assert_eq!(live.len(), 2);
        assert!(live["s2"].background);
        // `/clear` moved the job on to session s2; `claude attach` still
        // takes the id the job started with.
        assert_eq!(live["s2"].job_id, "2f84d5e1");
        let session = &live["s1"];
        assert!(!session.background);
        assert_eq!(session.job_id, "s1");
        assert_eq!(session.status, LiveStatus::Working);
        assert_eq!(session.cwd, PathBuf::from(r"C:\Users\me\app"));
        assert_eq!(session.host.as_deref(), Some("me@pc"));
        assert_eq!(session.name.as_deref(), Some("app-ed"));
        // A remote pid must not be mistaken for a local process.
        assert_eq!(session.local_pid(), None);

        // `claude agents` says busy while a background command runs after
        // the turn ended; the registry file says "shell".
        let registry = br#"{"pid":16704,"sessionId":"s1","cwd":"C:\\Users\\me\\app","status":"shell","statusUpdatedAt":1}
{"pid":99,"sessionId":"s3","cwd":"C:\\Users\\me\\app","status":"busy"}"#;
        let live = parse_running_sessions(json, registry, "me@pc").unwrap();
        assert_eq!(live.len(), 2);
        assert_eq!(live["s1"].status, LiveStatus::Idle);

        // The registry file of a background session says "bg".
        let registry = br#"{"pid":17000,"sessionId":"s2","cwd":"C:\\Users\\me\\app","kind":"bg","entrypoint":"cli","status":"busy","jobId":"2f84d5e1"}"#;
        let live = parse_running_sessions(json, registry, "me@pc").unwrap();
        assert!(live["s2"].background);
        assert_eq!(live["s2"].job_id, "2f84d5e1");
        assert_eq!(live["s2"].status, LiveStatus::Working);

        // Something the host's shell printed before the list is skipped.
        let banner = [b"[nvm] Welcome from .zshenv\n".as_slice(), json].concat();
        assert_eq!(
            parse_running_sessions(&banner, s1_file, "me@pc")
                .unwrap()
                .len(),
            2
        );

        // A `claude -p` run is left out, also one whose registry file
        // wasn't there yet when the files were read.
        let registry = br#"{"pid":16704,"sessionId":"s1","cwd":"C:\\Users\\me\\app","status":"busy","entrypoint":"sdk-cli"}"#;
        assert!(
            !parse_running_sessions(json, registry, "me@pc")
                .unwrap()
                .contains_key("s1")
        );
        let registry = br#"{"pid":17000,"sessionId":"s2","cwd":"C:\\Users\\me\\app","kind":"bg","entrypoint":"cli","status":"busy","jobId":"2f84d5e1"}"#;
        let live = parse_running_sessions(json, registry, "me@pc").unwrap();
        assert!(!live.contains_key("s1"));
        assert!(live.contains_key("s2"));
    }

    #[test]
    fn keeps_the_job_state_of_background_sessions_on_a_host() {
        let json = br#"[{"pid":17000,"id":"2f84d5e1","cwd":"/work","kind":"background","sessionId":"s2","status":"idle","state":"blocked"}]"#;
        // Until a job line comes, what the list says stays.
        let live = parse_running_sessions(json, b"", "devbox").unwrap();
        let state = |live: &HashMap<String, LiveSession>| {
            live["s2"].job.as_ref().and_then(|job| job.state.clone())
        };
        assert_eq!(state(&live).as_deref(), Some("blocked"));
        // The registry file takes the list's place and keeps its state.
        let file = r#"{"pid":17000,"sessionId":"s2","cwd":"/work","kind":"bg","entrypoint":"cli","status":"idle","jobId":"2f84d5e1"}"#;
        let live = parse_running_sessions(json, file.as_bytes(), "devbox").unwrap();
        assert_eq!(state(&live).as_deref(), Some("blocked"));
        // The registry script's job lines tell the rest; a broken one is
        // skipped.
        let registry = [
            file,
            "job\tbroken\t{not json",
            "job\t2f84d5e1\t{\"state\": \"blocked\",\"tempo\": \"blocked\",\"needs\": \"pick A or \\\"B\\\"\",\"detail\": \"\",\"updatedAt\": \"2026-10-23T00:05:10.378Z\"}",
        ]
        .join("\n");
        let live = parse_running_sessions(json, registry.as_bytes(), "devbox").unwrap();
        let job = live["s2"].job.clone().unwrap();
        assert_eq!(job.state.as_deref(), Some("blocked"));
        assert_eq!(job.tempo.as_deref(), Some("blocked"));
        assert_eq!(job.needs.as_deref(), Some(r#"pick A or "B""#));
        assert_eq!(job.detail, None);
        assert!(job.updated_at.is_some());
        // An interactive session has no job.
        let json = br#"[{"pid":16704,"cwd":"/work","kind":"interactive","sessionId":"s1","status":"idle"}]"#;
        let file = r#"{"pid":16704,"sessionId":"s1","cwd":"/work","kind":"interactive","entrypoint":"cli","status":"idle"}"#;
        let live = parse_running_sessions(json, file.as_bytes(), "devbox").unwrap();
        assert_eq!(live["s1"].job, None);
    }

    /// A plain Claude that `zed-term` keeps is a session tabs attach to,
    /// under its keeper's name, with what the sidebar's hooks wrote about
    /// its turn; one typed into a terminal stays as it is.
    #[test]
    fn tells_the_plain_sessions_zed_term_keeps_on_a_host() {
        let json = br#"[{"pid":16704,"cwd":"/work","kind":"interactive","sessionId":"s1","status":"idle"},{"pid":16900,"cwd":"/work","kind":"interactive","sessionId":"s3","status":"idle"}]"#;
        let registry = [
            r#"{"pid":16704,"sessionId":"s1","cwd":"/work","kind":"interactive","entrypoint":"cli","status":"idle","name":"work-ad","nameSource":"derived"}"#,
            r#"{"pid":16900,"sessionId":"s3","cwd":"/work","kind":"interactive","entrypoint":"cli","status":"idle","name":"work-f4","nameSource":"derived"}"#,
            "kept\tclaude-0b4f9c1e-2d7a-4e7b-9c3a-6f1d2e3a4b5c\t16704\t16700",
            "kept\tbroken",
            "turn\ts1\t{\"state\":\"blocked\",\"tempo\":\"blocked\",\"needs\":\"pick A or B\",\"detail\":\"two ways found\",\"updatedAt\":\"2026-11-26T00:05:10.378Z\",\"turn\":\"t1\",\"mode\":\"plan\"}",
            "turn\ts3\t{\"state\":\"done\",\"tempo\":\"idle\"}",
        ]
        .join("\n");
        let live = parse_running_sessions(json, registry.as_bytes(), "devbox").unwrap();
        let kept = &live["s1"];
        assert!(kept.plain && kept.background);
        assert_eq!(kept.job_id, "claude-0b4f9c1e-2d7a-4e7b-9c3a-6f1d2e3a4b5c");
        let job = kept.job.clone().unwrap();
        assert_eq!(job.state.as_deref(), Some("blocked"));
        assert_eq!(job.needs.as_deref(), Some("pick A or B"));
        assert!(job.updated_at.is_some());
        // A name made from the folder is no title for one of the sidebar's.
        assert_eq!(kept.name, None);
        assert_eq!(claude_live_title("s1", kept), "");
        let typed = &live["s3"];
        assert!(!typed.plain && !typed.background);
        assert_eq!(typed.job, None);
        // A Claude typed into a terminal keeps the folder's name as its
        // title, which tells several of them apart.
        assert_eq!(claude_live_title("s3", typed), "work-f4");
    }

    /// A Claude that ran `/clear` between the read of its registry file and
    /// the making of the list is the session the list names, not a session
    /// that went missing; the read ahead of a list, whose list is the older
    /// one, leaves it out.
    #[test]
    fn a_session_that_went_on_between_the_two_reads_is_listed() {
        let json = br#"[{"pid":16704,"cwd":"/work","kind":"interactive","sessionId":"after","status":"idle"}]"#;
        let registry = [
            r#"{"pid":16704,"sessionId":"before","cwd":"/work","kind":"interactive","entrypoint":"cli","status":"busy"}"#,
            "kept\tclaude-0b4f9c1e-2d7a-4e7b-9c3a-6f1d2e3a4b5c\t16704\t16700",
        ]
        .join("\n");
        let live = parse_running_sessions(json, registry.as_bytes(), "devbox").unwrap();
        assert!(!live.contains_key("before"), "{live:?}");
        let session = &live["after"];
        assert!(session.plain);
        assert_eq!(session.job_id, "claude-0b4f9c1e-2d7a-4e7b-9c3a-6f1d2e3a4b5c");
        assert_eq!(session.status, LiveStatus::Working);
        assert_eq!(parse_early_statuses(json, registry.as_bytes(), "devbox"), Some(HashMap::default()));
        // A run of `claude -p` that started after the files were read has no
        // file, and stays out.
        let json = br#"[{"pid":16999,"cwd":"/work","kind":"interactive","sessionId":"print","status":"busy"}]"#;
        let live = parse_running_sessions(json, registry.as_bytes(), "devbox").unwrap();
        assert!(live.is_empty(), "{live:?}");
    }

    /// On this machine the state file's pid alone doesn't make a session a
    /// kept one: its parent has to be the keeper the file names.
    #[test]
    fn a_kept_session_here_is_the_child_of_its_keeper() {
        let dir = tempfile::tempdir().unwrap();
        let kept_dir = dir.path().join("claude");
        let turns_dir = dir.path().join("turns");
        std::fs::create_dir_all(&kept_dir).unwrap();
        std::fs::create_dir_all(&turns_dir).unwrap();
        let state = |pid: u32, keeper: u32| {
            format!("session=s1\nstatus=idle\nsince=0\ntabs=1\npid={pid}\nkeeper={keeper}\nfolder=/work\n")
        };
        std::fs::write(kept_dir.join("claude-first"), state(41, 40)).unwrap();
        std::fs::write(kept_dir.join("claude-stale"), state(51, 50)).unwrap();
        std::fs::write(kept_dir.join("claude-starting"), state(0, 60)).unwrap();
        std::fs::write(kept_dir.join("claude-first.env"), "export A=1\n").unwrap();
        std::fs::write(kept_dir.join("s1.lock"), "").unwrap();
        let kept = read_kept(&kept_dir);
        assert_eq!(kept.len(), 2, "{kept:?}");
        let typed = |pid: u32| LiveSession {
            pid,
            host: None,
            background: false,
            ..live_session("/work", LiveStatus::Idle, 1)
        };
        let mut live = HashMap::default();
        live.insert("s1".to_string(), typed(41));
        // A process that got the pid a stale file names, after a boot.
        live.insert("s2".to_string(), typed(51));
        // 41 runs under the keeper 40, with a process in between.
        mark_kept(&mut live, &kept, |pid| match pid {
            41 => Some(45),
            45 => Some(40),
            _ => None,
        });
        assert!(live["s1"].plain && live["s1"].background);
        assert_eq!(live["s1"].job_id, "claude-first");
        assert!(!live["s2"].plain && !live["s2"].background);
        // Its turn is told by the sidebar's hooks, under its session id.
        std::fs::write(
            turns_dir.join("s1"),
            r#"{"state":"failed","tempo":"idle","detail":"API error","turn":"t2"}"#,
        )
        .unwrap();
        read_job_states(&dir.path().join("jobs"), &turns_dir, &mut live);
        let job = live["s1"].job.clone().unwrap();
        assert_eq!(job.state.as_deref(), Some("failed"));
        assert_eq!(job.detail.as_deref(), Some("API error"));
        assert_eq!(live["s2"].job, None);
    }

    /// A read shows the statuses of now with the list of the read before,
    /// ahead of its own list, unless a background session of that list has
    /// no registry file of its process any more: its entry in the list says
    /// "busy" while a command of its ended turn runs, so a session that was
    /// being stopped showed as working until the new list came.
    #[test]
    fn early_statuses_need_the_registry_files_of_the_listed_processes() {
        let earlier = br#"[{"pid":17000,"id":"2f84d5e1","cwd":"/work","kind":"background","sessionId":"s2","status":"busy","state":"working"}]"#;
        let file = r#"{"pid":17000,"sessionId":"s2","cwd":"/work","kind":"bg","entrypoint":"cli","status":"idle","jobId":"2f84d5e1"}"#;
        let job = "job\t2f84d5e1\t{\"state\": \"failed\",\"tempo\": \"idle\"}";
        let registry = |file: &str| [file, job].join("\n");
        let live = parse_early_statuses(earlier, registry(file).as_bytes(), "devbox").unwrap();
        assert_eq!(live["s2"].status, LiveStatus::Idle);
        // How the turn ended comes from the job file, not from the list of
        // before, which still says "working".
        let state = live["s2"].job.as_ref().and_then(|job| job.state.clone());
        assert_eq!(state.as_deref(), Some("failed"));
        // Without a line of its job file the list of before would be all
        // there is to tell how the turn ended.
        assert!(parse_early_statuses(earlier, file.as_bytes(), "devbox").is_none());
        // Its file is gone: it was stopped.
        assert!(parse_early_statuses(earlier, job.as_bytes(), "devbox").is_none());
        // It runs in another process now.
        let restarted = registry(&file.replace("17000", "17001"));
        assert!(parse_early_statuses(earlier, restarted.as_bytes(), "devbox").is_none());
        // A list that can't be read gives nothing either.
        assert!(
            parse_early_statuses(b"claude: not found", registry(file).as_bytes(), "devbox")
                .is_none()
        );
        // An interactive session has no job file.
        let earlier = br#"[{"pid":16704,"cwd":"/work","kind":"interactive","sessionId":"s1","status":"busy"}]"#;
        let file = r#"{"pid":16704,"sessionId":"s1","cwd":"/work","kind":"interactive","entrypoint":"cli","status":"idle"}"#;
        let live = parse_early_statuses(earlier, file.as_bytes(), "devbox").unwrap();
        assert_eq!(live["s1"].status, LiveStatus::Idle);
    }

    #[test]
    fn reads_the_job_state_of_background_sessions() {
        let dir = tempfile::tempdir().unwrap();
        let sessions = dir.path().join("sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        let pid = std::process::id();
        std::fs::write(
            sessions.join(format!("{pid}.json")),
            format!(
                r#"{{"pid":{pid},"sessionId":"s1","cwd":"/work","kind":"bg","entrypoint":"cli","status":"idle","jobId":"8f6bf2d7"}}"#
            ),
        )
        .unwrap();
        let job_dir = dir.path().join("jobs").join("8f6bf2d7");
        std::fs::create_dir_all(&job_dir).unwrap();
        // Written pretty, with an object of its own further down.
        std::fs::write(
            job_dir.join("state.json"),
            r#"{
  "state": "failed",
  "tempo": "idle",
  "detail": "API Error: 400 Input is too long.",
  "needs": "",
  "updatedAt": "2026-10-23T00:05:10.378Z",
  "children": [{"state": "done", "kind": "pr"}]
}"#,
        )
        .unwrap();
        let alive = |pid, _| pid == std::process::id();
        let mut live = scan_registry(&sessions, alive);
        read_job_states(&dir.path().join("jobs"), &dir.path().join("turns"), &mut live);
        let job = live["s1"].job.clone().unwrap();
        assert_eq!(job.state.as_deref(), Some("failed"));
        assert_eq!(job.tempo.as_deref(), Some("idle"));
        assert_eq!(
            job.detail.as_deref(),
            Some("API Error: 400 Input is too long.")
        );
        assert_eq!(job.needs, None);
        // A job without its file has nothing to tell.
        std::fs::remove_file(job_dir.join("state.json")).unwrap();
        let mut live = scan_registry(&sessions, alive);
        read_job_states(&dir.path().join("jobs"), &dir.path().join("turns"), &mut live);
        assert_eq!(live["s1"].job, None);
    }

    #[test]
    fn reads_the_wakeup_of_a_transcript() {
        let wakeup = |at: u64| {
            format!(
                r#"{{"type":"user","message":{{"role":"user","content":[{{"type":"tool_result","content":"Next wakeup"}}]}},"toolUseResult":{{"scheduledFor":{at},"clampedDelaySeconds":1500}}}}"#
            )
        };
        let lines = wakeup(1792409760000) + "\n";
        assert_eq!(
            stats_from_tail(lines.as_bytes(), true).wakeup_at,
            Some(1792409760000)
        );
        // A later call stopped the wakeups.
        let lines = [wakeup(1792409760000), wakeup(0)].join("\n") + "\n";
        assert_eq!(stats_from_tail(lines.as_bytes(), true).wakeup_at, None);
        // A reply that quotes the field doesn't count.
        let quoted = r#"{"type":"assistant","message":{"model":"claude-opus-5-5","role":"assistant","content":[{"type":"text","text":"\"toolUseResult\":{\"scheduledFor\":5}"}]}}"#;
        let lines = format!("{quoted}\n");
        assert_eq!(stats_from_tail(lines.as_bytes(), true).wakeup_at, None);
    }

    #[test]
    fn a_session_waiting_for_its_wakeup_has_work_left() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1000);
        let mut live = live_session("/work", LiveStatus::Idle, 1);
        assert!(!live.has_work_left(now));
        live.wakeup_at = Some(now + Duration::from_secs(60));
        assert!(live.waits_for_wakeup(now));
        assert!(live.has_work_left(now));
        // Once the time passed, or while it works, it doesn't wait.
        assert!(!live.waits_for_wakeup(now + Duration::from_secs(61)));
        live.status = LiveStatus::Working;
        assert!(!live.waits_for_wakeup(now));
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn rejects_pids_reused_after_the_session_started() {
        let pid = std::process::id();
        assert!(process_alive(pid, Some(SystemTime::now())));
        assert!(!process_alive(pid, Some(SystemTime::UNIX_EPOCH)));
    }

    #[test]
    fn reads_git_branch() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("-work-app");
        std::fs::create_dir(&project).unwrap();
        write_lines(
            &project.join("s1.jsonl"),
            &[&PROMPT.replace(r#""cwd""#, r#""gitBranch":"main","cwd""#)],
        );
        write_lines(
            &project.join("s2.jsonl"),
            &[&PROMPT.replace(r#""cwd""#, r#""gitBranch":"HEAD","cwd""#)],
        );
        let sessions = scan_projects(dir.path(), &mut HashMap::default());
        let branch_of = |id: &str| {
            sessions
                .iter()
                .find(|session| session.id == id)
                .and_then(|session| session.git_branch.clone())
        };
        assert_eq!(branch_of("s1").as_deref(), Some("main"));
        assert_eq!(branch_of("s2"), None);
    }

    #[test]
    fn collects_stats_and_activity() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("-work-app");
        std::fs::create_dir(&project).unwrap();
        let path = project.join("s1.jsonl");
        let typed = PROMPT.replace(r#""cwd""#, r#""promptSource":"typed","cwd""#);
        let reply = r#"{"parentUuid":"a","isSidechain":false,"message":{"model":"claude-opus-5-5","role":"assistant","content":[{"type":"tool_use","name":"Bash","input":{"command":"cargo build\necho done"}}],"usage":{"input_tokens":2,"cache_creation_input_tokens":10,"cache_read_input_tokens":100}},"type":"assistant"}"#;
        let mut files = HashMap::default();
        let stats = |files: &mut HashMap<PathBuf, FileState>| {
            scan_projects(dir.path(), files)[0].stats.clone()
        };

        write_lines(&path, &[&typed, &typed, reply]);
        let first = stats(&mut files);
        assert_eq!(first.turns, 2);
        assert_eq!(&*first.search_text, "fix the   build\nfix the   build\n");
        assert_eq!(first.model.as_deref(), Some("claude-opus-5-5"));
        assert_eq!(first.context_tokens, Some(112));
        assert_eq!(first.activity, Activity::Tool("Bash · cargo build".into()));

        write_lines(
            &path,
            &[
                r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"x","content":"ok"}]}}"#,
                r#"{"type":"last-prompt","lastPrompt":"fix  the build"}"#,
                r#"{"type":"cost-state","totalCostUSD":1.5,"totalLinesAdded":10,"totalLinesRemoved":2}"#,
            ],
        );
        let second = stats(&mut files);
        assert_eq!(second.activity, Activity::Thinking);
        assert_eq!(second.last_prompt.as_deref(), Some("fix the build"));
        assert_eq!(second.cost_usd, Some(1.5));
        assert_eq!(
            (second.lines_added, second.lines_removed),
            (Some(10), Some(2))
        );
        assert_eq!(second.turns, 2);

        // Claude Code writes the next "last-prompt" record only when the turn
        // after this one starts.
        write_lines(
            &path,
            &[&PROMPT
                .replace("fix the   build", "now  run the tests")
                .replace(r#""cwd""#, r#""promptSource":"typed","cwd""#)],
        );
        let third = stats(&mut files);
        assert_eq!(third.last_prompt.as_deref(), Some("now run the tests"));
        assert_eq!(third.turns, 3);

        // A message sent while Claude worked, which it took into that turn,
        // and a note Claude Code queued itself.
        write_lines(
            &path,
            &[
                r#"{"parentUuid":"b","attachment":{"type":"queued_command","prompt":"and  the docs","commandMode":"prompt","origin":{"kind":"human"},"humanTurn":true},"type":"attachment"}"#,
                r#"{"parentUuid":"c","attachment":{"type":"queued_command","prompt":"<task-notification>x</task-notification>","commandMode":"task-notification","origin":{"kind":"task-notification"}},"type":"attachment"}"#,
            ],
        );
        let fourth = stats(&mut files);
        assert_eq!(fourth.last_prompt.as_deref(), Some("and the docs"));
        assert_eq!(fourth.turns, 4);
        assert_eq!(
            fourth.prompts.last().map(String::as_str),
            Some("and  the docs")
        );
    }

    #[test]
    fn reads_stats_from_the_end_of_a_transcript() {
        let typed = PROMPT.replace(r#""cwd""#, r#""promptSource":"typed","cwd""#);
        let reply = r#"{"parentUuid":"a","message":{"model":"claude-opus-5-5","role":"assistant","content":[{"type":"tool_use","name":"Bash","input":{"command":"cargo test"}}],"usage":{"input_tokens":2,"cache_creation_input_tokens":10,"cache_read_input_tokens":100}},"type":"assistant"}"#;
        let last_prompt = r#"{"type":"last-prompt","lastPrompt":"run the tests"}"#;
        // The tail starts in the middle of a line, and Claude is still
        // writing the last one.
        let tail = format!("ld\"}}}}\n{typed}\n{last_prompt}\n{reply}\n{{\"type\":\"assi");

        let stats = stats_from_tail(tail.as_bytes(), false);
        // The message you typed tells the last prompt; a fork copies its
        // original's "last-prompt" record after its own first message.
        assert_eq!(stats.last_prompt.as_deref(), Some("fix the build"));
        assert_eq!(stats.title, None);
        // Claude Code's records can be large enough that the end of the
        // transcript has no message you typed, only the record.
        let without_typed = format!("x\n{last_prompt}\n{reply}\n");
        assert_eq!(
            stats_from_tail(without_typed.as_bytes(), false)
                .last_prompt
                .as_deref(),
            Some("run the tests")
        );
        // A pasted image's upload path shows as its file name, as in the
        // tab's title.
        let uploaded = r#"{"type":"last-prompt","lastPrompt":"@/tmp/zed-uploads/image-1.png which two colors"}"#;
        assert_eq!(
            stats_from_tail(format!("x\n{uploaded}\n{reply}\n").as_bytes(), false)
                .last_prompt
                .as_deref(),
            Some("@image-1.png which two colors")
        );
        let titled =
            format!("x\n{{\"type\":\"ai-title\",\"aiTitle\":\"Run the tests\"}}\n{reply}\n");
        assert_eq!(
            stats_from_tail(titled.as_bytes(), false).title.as_deref(),
            Some("Run the tests")
        );
        assert_eq!(stats.model.as_deref(), Some("claude-opus-5-5"));
        assert_eq!(stats.context_tokens, Some(112));
        assert_eq!(stats.activity, Activity::Tool("Bash · cargo test".into()));
        // Part of a transcript can't tell how many turns it had.
        assert_eq!(stats.turns, 0);

        let whole = format!("{typed}\n{reply}\n");
        assert_eq!(stats_from_tail(whole.as_bytes(), true).turns, 1);
    }

    #[test]
    fn keeps_the_last_text_claude_wrote() {
        let prompt = |text: &str| {
            format!(
                r#"{{"promptSource":"typed","type":"user","message":{{"role":"user","content":"{text}"}},"cwd":"/work/app"}}"#
            )
        };
        let reply = |content: &str, sidechain: bool| {
            format!(
                r#"{{"isSidechain":{sidechain},"message":{{"model":"claude-opus-5-5","role":"assistant","content":[{content}]}},"type":"assistant"}}"#
            )
        };
        let text = |text: &str| format!(r#"{{"type":"text","text":"{text}"}}"#);
        let tool = r#"{"type":"tool_use","name":"Bash","input":{"command":"cargo test"}}"#;
        let lines = [
            prompt("fix the build"),
            reply(&text("Fixed. Should I run the tests?"), false),
            prompt("yes"),
            reply(tool, false),
            // A subagent's text is not Claude's answer.
            reply(&text("subagent notes"), true),
            prompt("and lint too"),
        ];
        let whole = format!("{}\n", lines.join("\n"));
        let stats = stats_from_tail(whole.as_bytes(), true);
        assert_eq!(
            stats.last_reply.as_deref(),
            Some("Fixed. Should I run the tests?")
        );
        assert_eq!(*stats.prompts, ["fix the build", "yes", "and lint too"]);
        assert_eq!(stats.prompts_after_reply, 2);

        // An end of a transcript without Claude's text keeps what an earlier
        // read found, and every message in it came after that text.
        let tail = format!("x\n{}\n{}\n", prompt("again"), reply(tool, false));
        let mut later = stats_from_tail(tail.as_bytes(), false);
        assert_eq!(later.last_reply, None);
        keep_earlier_reply(&mut later, &stats);
        assert_eq!(
            later.last_reply.as_deref(),
            Some("Fixed. Should I run the tests?")
        );
        assert_eq!(later.prompts_after_reply, 1);
    }

    #[test]
    fn reads_the_context_window_and_the_last_turn() {
        // Lines of a Claude Code 2.1.302 transcript, shortened.
        let prompt = |text: &str, source: &str, at: &str| {
            format!(
                r#"{{"isSidechain":false,"promptSource":"{source}","type":"user","message":{{"role":"user","content":"{text}"}},"timestamp":"{at}","cwd":"/work/app","entrypoint":"cli"}}"#
            )
        };
        let request = |model: &str, betas: &str| {
            format!(
                r#"{{"type":"api-request","querySource":"repl_main_thread","params":{{"model":"{model}","anthropic_beta":[{betas}]}}}}"#
            )
        };
        let reply = |id: &str, stop: &str, output: u64, at: &str, sidechain: bool| {
            format!(
                r#"{{"isSidechain":{sidechain},"message":{{"model":"claude-opus-5-5","id":"{id}","role":"assistant","content":[{{"type":"text","text":"OK"}}],"stop_reason":"{stop}","usage":{{"input_tokens":2,"cache_creation_input_tokens":100,"cache_read_input_tokens":38000,"output_tokens":{output}}}}},"type":"assistant","timestamp":"{at}"}}"#
            )
        };
        let sleep = prompt("Run sleep 40", "typed", "2026-10-17T02:18:10.331Z");
        let lines = [
            sleep.clone(),
            request(
                "global.anthropic.claude-sonnet-4-5",
                r#""context-1m-2025-08-07","interleaved-thinking-2025-05-14""#,
            ),
            reply("msg_a", "tool_use", 80, "2026-10-17T02:18:12.897Z", false),
            // A subagent's reply belongs to its own turn.
            reply("msg_s", "end_turn", 500, "2026-10-17T02:18:30.000Z", true),
            // Claude writes a reply of two blocks on two lines.
            reply("msg_b", "end_turn", 6, "2026-10-17T02:18:55.450Z", false),
            reply("msg_b", "end_turn", 6, "2026-10-17T02:18:55.450Z", false),
        ];
        let whole = format!("{}\n", lines.join("\n"));
        let stats = stats_from_tail(whole.as_bytes(), true);
        assert_eq!(stats.context_window, Some(1_000_000));
        assert_eq!(stats.context_tokens, Some(38_102));
        assert_eq!(
            stats.last_turn,
            Some(LastTurn {
                duration_ms: 45_119,
                output_tokens: 86,
            })
        );

        // Claude's own count of the time wins, and a turn that is still on
        // leaves the last one shown.
        let duration =
            r#"{"type":"system","subtype":"turn_duration","durationMs":46588,"isMeta":false}"#;
        let next = prompt("say only OK", "typed", "2026-10-17T02:20:00.000Z");
        let whole = format!("{}\n{duration}\n{next}\n", lines.join("\n"));
        let stats = stats_from_tail(whole.as_bytes(), true);
        assert_eq!(
            stats.last_turn,
            Some(LastTurn {
                duration_ms: 46_588,
                output_tokens: 86,
            })
        );

        // A background task's message starts a turn, and doesn't count as
        // one of yours.
        let notification = prompt(
            "<task-notification>done</task-notification>",
            "system",
            "2026-10-17T02:21:00.000Z",
        );
        let answer = reply("msg_c", "end_turn", 30, "2026-10-17T02:21:04.000Z", false);
        let whole = format!("{sleep}\n{notification}\n{answer}\n");
        let stats = stats_from_tail(whole.as_bytes(), true);
        assert_eq!(stats.turns, 1);
        assert_eq!(
            stats.last_turn,
            Some(LastTurn {
                duration_ms: 4_000,
                output_tokens: 30,
            })
        );

        // An end of the transcript without the reply keeps what an earlier
        // read found.
        let mut later = stats_from_tail(b"{\"type\":\"last-prompt\"}\n", false);
        keep_earlier_reply(&mut later, &stats);
        assert_eq!(later.context_tokens, Some(38_102));
        assert_eq!(later.model.as_deref(), Some("claude-opus-5-5"));

        // Without the long context beta an older model has the usual window,
        // and a Claude 5 model still has the long one, as in a Claude Code
        // 2.1.312 transcript on 2026-10-28.
        let window = |model: &str| {
            let tail = format!(
                "{}\n",
                request(model, r#""interleaved-thinking-2025-05-14""#)
            );
            stats_from_tail(tail.as_bytes(), true).context_window
        };
        assert_eq!(window("claude-haiku-4-5"), Some(200_000));
        assert_eq!(window("global.anthropic.claude-opus-5-5"), Some(1_000_000));
        assert_eq!(window("claude-fable-5-1"), Some(1_000_000));
        assert_eq!(window("us.anthropic.claude-sonnet-5-5"), Some(1_000_000));
        assert_eq!(window("claude-haiku-5-5"), Some(1_000_000));
    }

    #[test]
    fn marks_forks() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("-work-app");
        std::fs::create_dir(&project).unwrap();
        let prompt = PROMPT.replace(r#""cwd""#, r#""uuid":"m1","cwd""#);
        write_lines(&project.join("original.jsonl"), &[&prompt]);
        std::thread::sleep(Duration::from_millis(20));
        write_lines(&project.join("fork.jsonl"), &[&prompt]);
        let sessions = scan_projects(dir.path(), &mut HashMap::default());
        let forked = |id: &str| {
            sessions
                .iter()
                .find(|session| session.id == id)
                .unwrap()
                .forked
        };
        assert!(!forked("original"));
        assert!(forked("fork"));
        let original = |id: &str| {
            sessions
                .iter()
                .find(|session| session.id == id)
                .unwrap()
                .forked_from
                .clone()
        };
        assert_eq!(original("original"), None);
        assert_eq!(original("fork"), Some("original".to_string()));
    }

    /// Claude Code marks every record a fork copied with the session it came
    /// from, so a fork of a fork names the fork, also when the oldest
    /// session with the same first message is another one.
    #[test]
    fn reads_the_original_of_a_fork() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("-work-app");
        std::fs::create_dir(&project).unwrap();
        let prompt = PROMPT.replace(r#""cwd""#, r#""uuid":"m1","cwd""#);
        let copied = |from: &str| {
            prompt.replace(
                r#""cwd""#,
                &format!(r#""forkedFrom":{{"sessionId":"{from}","messageUuid":"m1"}},"cwd""#),
            )
        };
        write_lines(&project.join("original.jsonl"), &[&prompt]);
        std::thread::sleep(Duration::from_millis(20));
        write_lines(&project.join("fork.jsonl"), &[&copied("original")]);
        std::thread::sleep(Duration::from_millis(20));
        write_lines(&project.join("fork-of-fork.jsonl"), &[&copied("fork")]);
        // A fork can name itself only through a broken transcript.
        write_lines(&project.join("broken.jsonl"), &[&copied("broken")]);
        let sessions = scan_projects(dir.path(), &mut HashMap::default());
        let session = |id: &str| sessions.iter().find(|session| session.id == id).unwrap();
        assert_eq!(session("original").forked_from, None);
        assert!(!session("original").forked);
        assert_eq!(session("fork").forked_from.as_deref(), Some("original"));
        assert_eq!(session("fork-of-fork").forked_from.as_deref(), Some("fork"));
        assert!(session("fork-of-fork").forked);
        assert_eq!(session("broken").forked_from.as_deref(), Some("original"));
    }

    #[test]
    fn reads_the_end_of_a_transcript() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s1.jsonl");
        write_lines(
            &path,
            &[
                &PROMPT.replace(r#""cwd""#, r#""promptSource":"typed","cwd""#),
                r#"{"type":"assistant","message":{"content":[{"type":"thinking","thinking":"hmm"},{"type":"text","text":"Looking."},{"type":"tool_use","id":"t1","name":"Bash","input":{"command":"cargo build"}}]}}"#,
                r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t1","content":[{"type":"text","text":"ok"}]}]}}"#,
                r#"{"type":"user","message":{"content":"Another Claude session sent a message: <teammate-message>x</teammate-message>"}}"#,
                r#"{"type":"user","message":{"content":"[Request interrupted by user]"}}"#,
                r#"{"type":"user","promptSource":"system","message":{"content":"<task-notification>x</task-notification>"}}"#,
                r#"{"type":"user","isMeta":true,"message":{"content":"<system-reminder>x</system-reminder>"}}"#,
                r#"{"type":"user","message":{"content":"<command-name>/review</command-name><command-args>diff</command-args>"}}"#,
                r#"{"type":"user","isCompactSummary":true,"message":{"content":"This session is being continued"}}"#,
                r#"{"attachment":{"type":"queued_command","prompt":"and the docs","commandMode":"prompt","origin":{"kind":"human"}},"type":"attachment"}"#,
                r#"{"type":"assistant","message":{"content":[{"type":"text","text":"Done."}]}}"#,
            ],
        );
        let (items, earlier) = read_transcript_tail(&path, 6).unwrap();
        assert_eq!(earlier, 1);
        assert_eq!(
            items,
            [
                TranscriptItem::Claude("Looking.".into()),
                TranscriptItem::Tool(ToolCall {
                    id: "t1".into(),
                    name: "Bash".into(),
                    input: serde_json::json!({"command": "cargo build"}),
                    result: Some(ToolResult {
                        text: "ok".into(),
                        is_error: false,
                    }),
                }),
                TranscriptItem::Interrupted,
                TranscriptItem::You("/review diff".into()),
                TranscriptItem::You("and the docs".into()),
                TranscriptItem::Claude("Done.".into()),
            ]
        );
    }

    #[test]
    fn a_message_claude_dropped_is_left_out() {
        let prompt = |uuid: &str, parent: &str, text: &str| {
            format!(
                r#"{{"parentUuid":"{parent}","promptSource":"typed","type":"user","message":{{"role":"user","content":"{text}"}},"uuid":"{uuid}"}}"#
            )
        };
        let reply = |uuid: &str, parent: &str, text: &str| {
            format!(
                r#"{{"parentUuid":"{parent}","type":"assistant","message":{{"content":[{{"type":"text","text":"{text}"}}]}},"uuid":"{uuid}"}}"#
            )
        };
        // "say B" was stopped and taken back; "say C" went in its place.
        let lines = [
            prompt("p1", "root", "say A"),
            reply("r1", "p1", "A"),
            prompt("p2", "r1", "say B"),
            r#"{"parentUuid":"p2","type":"user","message":{"content":"[Request interrupted by user]"},"uuid":"i2"}"#.to_string(),
            prompt("p3", "r1", "say C"),
            reply("r3", "p3", "C"),
        ];
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s1.jsonl");
        write_lines(&path, &lines.iter().map(String::as_str).collect::<Vec<_>>());
        let (items, earlier) = read_transcript_tail(&path, 10).unwrap();
        assert_eq!(earlier, 0);
        assert_eq!(
            items,
            [
                TranscriptItem::You("say A".into()),
                TranscriptItem::Claude("A".into()),
                TranscriptItem::You("say C".into()),
                TranscriptItem::Claude("C".into()),
            ]
        );
        let whole = lines.join("\n") + "\n";
        let stats = stats_from_tail(whole.as_bytes(), true);
        assert_eq!(stats.turns, 2);
        assert_eq!(stats.last_prompt.as_deref(), Some("say C"));
    }

    #[test]
    fn lists_running_sessions_without_a_prompt() {
        let started = SystemTime::now();
        let live = |cwd: &str| LiveSession {
            pid: 1,
            status: LiveStatus::Idle,
            status_since: None,
            cwd: PathBuf::from(cwd),
            started_at: Some(started),
            host: None,
            background: false,
            name: None,
            running_command: false,
            job_id: "job".to_string(),
            tmux: None,
            version: None,
            job: None,
            wakeup_at: None,
            agent: Agent::Claude,
            plain: false,
            name_derived: false,
            reported: None,
        };
        let mut sessions = vec![ClaudeSession {
            id: "old".into(),
            cwd: PathBuf::from("/work/app"),
            title: "Old".into(),
            created: SystemTime::UNIX_EPOCH,
            modified: SystemTime::UNIX_EPOCH,
            git_branch: None,
            forked: false,
            forked_from: None,
            stats: SessionStats::default(),
            path: None,
            host: None,
            agent: Agent::Claude,
        }];
        let live: HashMap<String, LiveSession> = [
            ("old".to_string(), live("/work/app")),
            ("new".to_string(), live("/work/web")),
        ]
        .into_iter()
        .collect();
        add_new_live_sessions(&mut sessions, &live);
        let ids: Vec<&str> = sessions.iter().map(|session| session.id.as_str()).collect();
        assert_eq!(ids, ["new", "old"]);
        assert_eq!(sessions[0].cwd, PathBuf::from("/work/web"));
        assert!(sessions[0].title.is_empty());
    }

    #[test]
    fn skips_spare_processes() {
        let dir = tempfile::tempdir().unwrap();
        let pid = std::process::id();
        let alive = |pid, _| pid == std::process::id();
        // Claude Code's list of sessions claims a spare background process,
        // and its registry file looks like a new background session's.
        std::fs::write(
            dir.path().join(format!("{pid}.json")),
            format!(
                r#"{{"pid":{pid},"sessionId":"e9ba5660-1","cwd":"/work/app","kind":"bg","entrypoint":"cli","jobId":"e9ba5660","spare":true}}"#
            ),
        )
        .unwrap();
        assert!(scan_registry(dir.path(), alive).is_empty());

        std::fs::write(
            dir.path().join(format!("{pid}.json")),
            format!(
                r#"{{"pid":{pid},"sessionId":"e9ba5660-1","cwd":"/work/app","kind":"bg","entrypoint":"cli","jobId":"e9ba5660","spare":false}}"#
            ),
        )
        .unwrap();
        assert!(scan_registry(dir.path(), alive).contains_key("e9ba5660-1"));
    }

    #[test]
    fn marks_forks_the_sidebar_started() {
        let session = |id: &str| ClaudeSession {
            id: id.to_string(),
            cwd: PathBuf::from("/work"),
            title: "Kiwi".to_string(),
            created: SystemTime::UNIX_EPOCH,
            modified: SystemTime::UNIX_EPOCH,
            git_branch: None,
            forked: false,
            forked_from: None,
            stats: SessionStats::default(),
            path: None,
            host: Some("pc".to_string()),
            agent: Agent::Claude,
        };
        let mut store = ClaudeSessionStore {
            sessions: Vec::new(),
            live: HashMap::default(),
            local_sessions: Vec::new(),
            local_live: HashMap::default(),
            local_scans: HashMap::default(),
            local_collisions: HashSet::default(),
            remote: HashMap::default(),
            hosts: HashMap::default(),
            host_generation: 0,
            cached_remote: HashMap::from_iter([(
                ("pc".to_string(), PathBuf::from("/work")),
                vec![session("original"), session("fork")],
            )]),
            history_errors: HashMap::default(),
            listed: HashSet::default(),
            forks: HashMap::from_iter([
                ("fork".to_string(), Some("original".to_string())),
                ("old fork".to_string(), None),
            ]),
            installed: HashSet::default(),
            stopping: HashMap::default(),
            loaded: true,
            _tasks: Vec::new(),
        };
        store.merge();
        let forked = |store: &ClaudeSessionStore, id: &str| {
            store
                .sessions
                .iter()
                .find(|session| session.id == id)
                .unwrap()
                .forked
        };
        assert!(forked(&store, "fork"));
        assert!(!forked(&store, "original"));
        let original = |store: &ClaudeSessionStore, id: &str| {
            store
                .sessions
                .iter()
                .find(|session| session.id == id)
                .and_then(|session| session.forked_from.clone())
        };
        assert_eq!(original(&store, "fork"), Some("original".to_string()));
        assert_eq!(original(&store, "original"), None);
    }

    #[test]
    fn a_cleared_background_job_is_not_titled_after_its_first_conversation() {
        let live = |job_id: &str| LiveSession {
            pid: 1,
            status: LiveStatus::Idle,
            status_since: None,
            cwd: PathBuf::from("/work"),
            started_at: None,
            host: Some("pc".to_string()),
            background: true,
            // `claude --bg "<prompt>"` names the job after the prompt.
            name: Some("Reply with the single word kiwi".to_string()),
            running_command: false,
            job_id: job_id.to_string(),
            tmux: None,
            version: None,
            job: None,
            wakeup_at: None,
            agent: Agent::Claude,
            plain: false,
            name_derived: false,
            reported: None,
        };
        let title = |id: &str, job_id: &str| live_session_row(id, &live(job_id)).title;
        assert_eq!(
            title("3574335e-1", "3574335e"),
            "Reply with the single word kiwi"
        );
        // After `/clear` the job shows a new conversation.
        assert_eq!(title("2c5307f4-1", "3574335e"), "");
    }

    /// Prints what the store sees in the real `~/.claude`. Run with
    /// `cargo test -p claude_sessions -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn print_real_sessions() {
        let claude_dir = util::paths::home_dir().join(".claude");
        let start = std::time::Instant::now();
        let mut files = HashMap::default();
        let sessions = scan_projects(&claude_dir.join("projects"), &mut files);
        let first_scan = start.elapsed();
        let start = std::time::Instant::now();
        scan_projects(&claude_dir.join("projects"), &mut files);
        let second_scan = start.elapsed();
        let live = scan_registry(&claude_dir.join("sessions"), process_alive);

        println!(
            "{} sessions from {} files, first scan {first_scan:?}, second scan {second_scan:?}",
            sessions.len(),
            files.len()
        );
        for session in sessions.iter().take(15) {
            let status = live.get(&session.id).map(|live| live.status);
            println!(
                "{:?} {} | {} | {:?}",
                status,
                session.cwd.display(),
                session.title,
                session.stats
            );
        }
        println!("live: {live:?}");
    }
}
