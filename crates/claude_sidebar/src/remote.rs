//! Claude sessions in the SSH projects open in a window, read through Zed's
//! own connection to each host. `claude agents --json` lists the running
//! ones, the end of their transcripts tells what they are doing, and Claude's
//! ACP adapter, the one Zed's agent panel talks to, lists the rest. Zed's
//! server on the host watches Claude's files, so changes show within about a
//! second.

use acp_thread::{AgentSessionInfo, AgentSessionList, AgentSessionListRequest};
use agent_servers::{AgentServer, CLAUDE_AGENT_ID, CustomAgentServer};
use agent_ui::{Agent, AgentPanel, agent_connection_store::AgentConnectionEntry};
use anyhow::{Context as _, Result, anyhow};
use base64::Engine as _;
use claude_sessions::{
    ClaudeSession, ClaudeSessionStore, LiveSession, LiveStatus, RemoteFolderKey, SessionStats,
};
use collections::{HashMap, HashSet};
use futures::{AsyncWriteExt as _, FutureExt as _, StreamExt as _, channel::mpsc};
use gpui::{
    App, AppContext as _, AsyncApp, BackgroundExecutor, Entity, EntityId, Global, Subscription,
    Task, WeakEntity,
};
use project::{AgentId, Worktree};
use remote::RemoteConnectionOptions;
use remote::remote_client::Interactive;
use serde::{Deserialize, Serialize};
use std::{
    cell::{Cell, RefCell},
    path::{Path, PathBuf},
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant, SystemTime},
};
use util::{ResultExt as _, command::Stdio};
use workspace::Workspace;

use crate::agent_driver;

/// Starts the error shown on a folder when the host's running sessions
/// can't be listed, rather than its earlier ones.
pub(crate) const RUNNING_LIST_ERROR: &str =
    "Couldn't list the Claude sessions running on this host: ";
/// Starts the error shown on a folder whose earlier sessions were listed,
/// but can't be listed again.
pub(crate) const STALE_HISTORY_ERROR: &str =
    "Couldn't refresh this folder's earlier sessions, so they may be out of date: ";
/// After this many failed lists in a row, the folder shows that its earlier
/// sessions may be out of date.
const STALE_HISTORY_FAILURES: u32 = 3;
/// How often the host's reader checks which sessions run when Claude's files
/// can't be watched. Each check runs `claude` on the host, which takes under
/// a second over the connection Zed keeps open.
const POLL_INTERVAL: Duration = Duration::from_secs(3);
/// How often the host's reader checks which sessions run while it watches
/// Claude's files, whatever else changes there: a watch can stop sending
/// without a word, and a Claude that crashed leaves its registry file.
const RUNNING_INTERVAL: Duration = Duration::from_secs(5);
/// How long the other workspaces on a host wait for its reader before one of
/// them checks the host itself.
const RUNNING_TAKEOVER: Duration = Duration::from_secs(15);
/// Changes come in bursts while Claude writes, and are handled together.
const DEBOUNCE: Duration = Duration::from_millis(100);
/// A status changes with one write of a registry file, which Zed's server
/// tells of 100 ms later, so the row follows it without more of a wait.
const STATUS_DEBOUNCE: Duration = Duration::from_millis(20);
/// Claude Code writes a background session's job file within milliseconds
/// of its registry file, before or after it, and nothing watches the job
/// files: a read for a status change that finds an idle session whose job
/// file still tells of a running turn is followed by one more, as on this
/// machine. Without it the turn's end waited for the next read, up to
/// `RUNNING_INTERVAL`, to tell how it ended.
const JOB_FILE_FOLLOWS: Duration = Duration::from_millis(250);
/// How often the ends of transcripts are read while only they change: a
/// working Claude adds to its transcript with every tool call, and each
/// read is a command on the host and a rebuild of every window's list
/// (one about every 130 ms before 2026-11-13).
const TRANSCRIPT_INTERVAL: Duration = Duration::from_millis(500);
/// The full list only changes when a session starts or ends, which the
/// running list shows, or when you work in one outside this window.
const HISTORY_INTERVAL: Duration = Duration::from_secs(60);
/// How often the reader reads the host's marks ([`crate::marks`]) when no
/// change of them came: Zed's server tells of changes, but may drop the
/// folder it watches.
const MARKS_INTERVAL: Duration = Duration::from_secs(30);
/// An adapter that hasn't answered by then is asked again later, so the
/// running sessions keep their status meanwhile.
const HISTORY_TIMEOUT: Duration = Duration::from_secs(30);
/// The agent panel and Claude's adapter load a while after the project
/// opens. Each failure after that waits twice as long, up to the most.
const HISTORY_RETRY: Duration = Duration::from_secs(10);
/// A project that just opened loads its agent panel a moment later; no
/// warning for that.
const PANEL_NOT_LOADED: &str = "the agent panel has not loaded yet";
const MAX_HISTORY_RETRY: Duration = Duration::from_secs(5 * 60);
/// Watching Claude's files fails on a host where Claude hasn't made its
/// folders yet, so it is tried again this often.
const WATCH_RETRY: Duration = Duration::from_secs(60);
/// How long a command on the host may take. One that hangs would hold up
/// every later read of the folder.
const COMMAND_TIMEOUT: Duration = Duration::from_secs(60);
/// A running session's last prompt and Claude's latest reply are nearly
/// always in this much of the end of its transcript.
const TAIL_BYTES: u64 = 64 * 1024;
/// How much of the end of a transcript is read on a Unix host before the
/// records no reader needs are left out and `TAIL_BYTES` are kept: Claude
/// Code 2.1.302 writes a snapshot of its prompt and tools (60 to 120 KB)
/// after a session's first answer, and its requests (about 235 KB), which
/// would push the answer out of `TAIL_BYTES`.
const WINDOW_BYTES: u64 = 1024 * 1024;
/// The start of a transcript that holds its first entrypoint.
const HEAD_BYTES: u64 = 64 * 1024;

/// The folder of an SSH project with one folder, and the host as Zed names
/// the connection.
pub(crate) struct RemoteFolder {
    pub host: String,
    pub root: PathBuf,
    pub options: RemoteConnectionOptions,
}

impl RemoteFolder {
    fn key(&self) -> RemoteFolderKey {
        (self.host.clone(), self.root.clone())
    }
}

pub(crate) fn remote_folder(workspace: &Workspace, cx: &App) -> Option<RemoteFolder> {
    let options = workspace.project().read(cx).remote_connection_options(cx)?;
    match workspace.root_paths(cx).as_slice() {
        [root] => Some(RemoteFolder {
            host: options.display_name(),
            root: root.to_path_buf(),
            options,
        }),
        _ => None,
    }
}

/// The sessions last listed in each SSH folder, and how to connect to it.
/// With these the folder shows, and can be opened again, while no project
/// in the window is connected to it.
#[derive(Default, Serialize, Deserialize)]
pub(crate) struct RemoteCache {
    folders: Vec<CachedFolder>,
    /// The sessions that ran on each host when its list was last read, in
    /// the order of their rows. The list shows them so while the host isn't
    /// read, as after Zed starts with no project of the host open: before
    /// 2026-11-16 they were left out as stopped, and the host's machine
    /// went from the list.
    #[serde(default)]
    running: HashMap<String, Vec<String>>,
}

#[derive(Serialize, Deserialize)]
struct CachedFolder {
    host: String,
    root: PathBuf,
    options: RemoteConnectionOptions,
    sessions: Vec<ClaudeSession>,
}

impl RemoteCache {
    fn path() -> PathBuf {
        paths::data_dir().join("claude_sidebar_remote.json")
    }

    pub(crate) fn load() -> Self {
        let Ok(bytes) = std::fs::read(Self::path()) else {
            return Self::default();
        };
        serde_json::from_slice(&bytes)
            .log_err()
            .unwrap_or_else(|| crate::keep_unreadable(&Self::path()))
    }

    /// Whether the session ran on `host` when its list was last read.
    pub(crate) fn ran_last(&self, host: &str, session_id: &str) -> bool {
        self.ran_place(host, session_id).is_some()
    }

    /// The place the session's row had among those of the sessions that
    /// ran on `host` when its list was last read.
    pub(crate) fn ran_place(&self, host: &str, session_id: &str) -> Option<usize> {
        self.running
            .get(host)?
            .iter()
            .position(|id| id == session_id)
    }

    /// Remembers the sessions running on `host`, in the order of their
    /// rows, and saves them when they changed.
    pub(crate) fn remember_running(&mut self, host: &str, running: Vec<String>) {
        if self.running.get(host) == Some(&running) {
            return;
        }
        self.running.insert(host.to_string(), running);
        self.save().log_err();
    }

    /// Writes a new file and moves it into place, so a crash halfway doesn't
    /// leave a broken file behind.
    fn save(&self) -> Result<()> {
        let path = Self::path();
        let new_path = path.with_extension("json.new");
        std::fs::write(&new_path, serde_json::to_vec_pretty(self)?)?;
        std::fs::rename(&new_path, &path)?;
        Ok(())
    }

    pub(crate) fn sessions(&self) -> HashMap<RemoteFolderKey, Vec<ClaudeSession>> {
        self.folders
            .iter()
            .map(|folder| {
                (
                    (folder.host.clone(), folder.root.clone()),
                    folder.sessions.clone(),
                )
            })
            .collect()
    }

    fn folder_sessions(&self, host: &str, root: &Path) -> Vec<ClaudeSession> {
        self.folders
            .iter()
            .find(|folder| folder.host == host && folder.root == root)
            .map(|folder| folder.sessions.clone())
            .unwrap_or_default()
    }

    pub(crate) fn options(&self, host: &str, root: &Path) -> Option<RemoteConnectionOptions> {
        self.folders
            .iter()
            .find(|folder| folder.host == host && folder.root == root)
            .map(|folder| folder.options.clone())
    }

    /// How another folder on `host` was connected to.
    pub(crate) fn host_options(&self, host: &str) -> Option<RemoteConnectionOptions> {
        self.folders
            .iter()
            .find(|folder| folder.host == host)
            .map(|folder| folder.options.clone())
    }

    /// Remembers the folder's sessions, and tells whether they changed.
    fn remember(&mut self, folder: &RemoteFolder, sessions: &[ClaudeSession]) -> bool {
        // The file is plain text, so a password typed for the host stays out
        // of it. Zed asks for it again when it connects.
        let mut options = folder.options.clone();
        if let RemoteConnectionOptions::Ssh(ssh) = &mut options {
            ssh.password = None;
        }
        match self
            .folders
            .iter_mut()
            .find(|cached| cached.host == folder.host && cached.root == folder.root)
        {
            Some(cached) => {
                if cached.sessions == sessions && cached.options == options {
                    return false;
                }
                cached.options = options;
                cached.sessions = sessions.to_vec();
            }
            None => self.folders.push(CachedFolder {
                host: folder.host.clone(),
                root: folder.root.clone(),
                options,
                sessions: sessions.to_vec(),
            }),
        }
        true
    }

    /// Drops a folder that has no sessions left, and tells whether it was
    /// there.
    fn forget(&mut self, host: &str, root: &Path) -> bool {
        let count = self.folders.len();
        self.folders
            .retain(|folder| !(folder.host == host && folder.root == root));
        self.folders.len() != count
    }
}

/// Zed's server on the host watches Claude's files while this lives.
struct ClaudeFilesWatch {
    /// The project only holds hidden folders weakly.
    folders: Vec<Entity<Worktree>>,
    _subscription: Subscription,
}

impl ClaudeFilesWatch {
    /// A hidden folder the server drops leaves the project without any
    /// event, and its changes never come.
    fn is_in_project(&self, workspace: &WeakEntity<Workspace>, cx: &AsyncApp) -> bool {
        workspace
            .read_with(cx, |workspace, cx| {
                let project = workspace.project().read(cx);
                self.folders.iter().all(|folder| {
                    project
                        .worktree_for_id(folder.read(cx).id(), cx)
                        .is_some()
                })
            })
            .unwrap_or(false)
    }
}

/// What changed in Claude's files on the host.
#[derive(Default)]
struct Changes {
    /// A session started, ended or changed its status.
    registry: bool,
    /// Sessions whose transcript changed.
    transcripts: HashSet<String>,
    /// Another Mac changed the host's marks.
    marks: bool,
}

/// Keeps the store's list of the sessions in `workspace`'s folder up to date
/// until the workspace goes away. The sidebar removes the list when the
/// workspace leaves the window. What runs on the host is the same for every
/// workspace on it, so only the host's reader (see
/// [`ClaudeSessionStore::host_reader`]) watches Claude's files there and
/// reads them. Each workspace asks for its own folder's earlier sessions,
/// which the host lists one folder at a time through the reader's project
/// ([`list_folder`]).
pub(crate) fn watch(workspace: WeakEntity<Workspace>, cx: &mut App) -> Task<()> {
    let store = ClaudeSessionStore::global(cx);
    let shared = crate::SharedState::global(cx);
    let owner = workspace.entity_id();
    // What the reader read, or a new reader, wakes the other workspaces.
    let (host_tx, mut host_rx) = mpsc::unbounded::<()>();
    let mut generation = store.read(cx).host_generation();
    let host_subscription = cx.observe(&store, move |store, cx| {
        let current = store.read(cx).host_generation();
        if current != generation {
            generation = current;
            host_tx.unbounded_send(()).ok();
        }
    });
    let other_agents = cx.spawn({
        let workspace = workspace.clone();
        let store = store.clone();
        async move |cx| watch_other_agents(workspace, store, owner, cx).await
    });
    let claude = cx.spawn(async move |cx| {
        let _host_subscription = host_subscription;
        let (changes_tx, mut changes_rx) = mpsc::unbounded::<Changes>();
        let (history_tx, mut history_rx) = mpsc::unbounded::<Result<Vec<ClaudeSession>>>();
        let mut watcher: Option<ClaudeFilesWatch> = None;
        let mut seeded_history = false;
        let mut history = Vec::new();
        let now = cx.background_executor().now();
        let mut history_due = now;
        // A list of earlier sessions can take up to `HISTORY_TIMEOUT`, so it
        // runs apart and doesn't hold up which sessions run.
        let mut _history_task: Option<Task<()>> = None;
        let mut history_listing = false;
        let mut history_wanted = true;
        // A list of the folder that started after this serves the workspace:
        // when it last got one, or came to want one, see `list_in_turn`.
        let mut history_after = now;
        let mut listed_history: Option<Result<Vec<ClaudeSession>>> = None;
        let mut running_ids: Vec<String> = Vec::new();
        // The last prompt of each running session the folder's list doesn't
        // have yet. A new session gets its title once you write to it.
        let mut untitled_prompts: HashMap<String, Option<String>> = HashMap::default();
        // The adapter gives no creation times, so each session keeps the one
        // first seen, or its transcript's, and stays in its place.
        let mut created: HashMap<String, SystemTime> = HashMap::default();
        let mut changes = Changes {
            registry: true,
            ..Changes::default()
        };
        let mut last_error = None;
        let mut history_listed = false;
        let mut history_failures = 0;
        let mut history_retry = HISTORY_RETRY;
        let mut running_listed = false;
        // What `claude agents --json` printed last, see `read_running`.
        let mut running_list: Option<Vec<u8>> = None;
        // When the ends of transcripts were last read.
        let mut details_read_at: Option<Instant> = None;
        // Why the running sessions or the folder's sessions can't be read,
        // apart, so that one read working doesn't hide the other's failure.
        let mut running_error: Option<String> = None;
        let mut history_error: Option<String> = None;
        let mut shown_error: Option<String> = None;
        let mut last_running_try: Option<Instant> = None;
        // When to read again for a job file, see `JOB_FILE_FOLLOWS`.
        let mut job_file_due: Option<Instant> = None;
        let mut watch_due = now;
        // The host's other folders, the ones no window has open, are listed
        // apart, so their lists don't hold up this folder's status.
        let mut _closed_refresh: Option<Task<()>> = None;
        let closed_refreshing = Rc::new(Cell::new(false));
        let mut closed_due = now;
        let mut closed_running_ids: Vec<String> = Vec::new();
        let mut marks_due = now;
        loop {
            let now = cx.background_executor().now();
            // A project that is still connecting has no folder yet.
            let Ok(folder) = workspace.read_with(cx, |workspace, cx| remote_folder(workspace, cx))
            else {
                break;
            };
            // While the connection is down, nothing on the host can be read,
            // and the sessions keep what was read last.
            let connected = workspace
                .read_with(cx, |workspace, cx| {
                    workspace
                        .project()
                        .read(cx)
                        .remote_connection_state(cx)
                        .is_some_and(is_up)
                })
                .unwrap_or(false);
            store.update(cx, |store, cx| store.set_remote_connected(owner, connected, cx));
            // A connection coming back is noticed this often.
            let mut wake = now + POLL_INTERVAL;
            if let Some(folder) = folder.filter(|_| connected) {
                let host = folder.host.clone();
                // Changes on the host, a new list and a new reader wake the
                // loop as well.
                wake = now + HISTORY_INTERVAL;
                if !seeded_history {
                    seeded_history = true;
                    // Until the adapter answers, the folder shows what it
                    // listed last time.
                    history = shared.read_with(cx, |shared, _| {
                        shared
                            .remote_cache
                            .folder_sessions(&folder.host, &folder.root)
                    });
                    store.update(cx, |store, cx| {
                        store.set_remote_sessions(owner, folder.key(), history.clone(), &created, cx)
                    });
                }
                let is_reader =
                    store.read_with(cx, |store, _| store.host_reader(&host) == Some(owner));
                // The read for a job file is the reader's; left behind in a
                // workspace that no longer reads, it would wake this loop
                // every `DEBOUNCE` for good.
                if !is_reader {
                    job_file_due = None;
                }
                let mut errors = Vec::new();
                if is_reader {
                    if watcher
                        .as_ref()
                        .is_some_and(|watcher| !watcher.is_in_project(&workspace, cx))
                    {
                        log::warn!(
                            "Zed's server on {host} dropped the folders that watch Claude's files, adding them again"
                        );
                        watcher = None;
                        watch_due = now;
                    }
                    if watcher.is_none() && now >= watch_due {
                        // A server that doesn't answer would hold up the
                        // reads too.
                        let executor = cx.background_executor().clone();
                        let mut timeout = executor.timer(COMMAND_TIMEOUT).fuse();
                        let watch = watch_claude_files(&workspace, changes_tx.clone(), cx).fuse();
                        futures::pin_mut!(watch);
                        watcher = futures::select_biased! {
                            watch = watch => watch.log_err(),
                            _ = timeout => {
                                log::warn!("Zed's server on {host} took too long to watch Claude's files");
                                None
                            }
                        };
                        // From when the try ended, which can be a minute on.
                        watch_due = executor.now() + WATCH_RETRY;
                        // A workspace that just took over reads at once.
                        changes.registry = true;
                    }
                } else if watcher.take().is_some() {
                    // Another workspace reads the host now.
                    changes = Changes::default();
                }

                let read_at = store.read_with(cx, |store, _| store.host_read_at(&host));
                let interval = if !is_reader {
                    RUNNING_TAKEOVER
                } else if watcher.is_some() {
                    RUNNING_INTERVAL
                } else {
                    POLL_INTERVAL
                };
                let running_due = read_at.map_or(now, |read_at| read_at + interval).max(
                    last_running_try.map_or(now, |tried| tried + POLL_INTERVAL),
                );
                wake = wake.min(running_due).max(now);
                let follows_job_file = job_file_due.is_some_and(|due| now >= due);
                if (is_reader && (changes.registry || follows_job_file)) || now >= running_due {
                    last_running_try = Some(now);
                    job_file_due = None;
                    // Reading the environment and the command each have
                    // their own time limit.
                    let read_now = cx.background_executor().now();
                    // Another workspace checking the host because its reader
                    // didn't for a while doesn't wait for the reader's read,
                    // which hangs as long as its server doesn't answer.
                    let lease = if is_reader {
                        2 * COMMAND_TIMEOUT
                    } else {
                        RUNNING_TAKEOVER
                    };
                    let started = store.update(cx, |store, _| {
                        store.start_host_read(&host, owner, read_now, lease)
                    });
                    if started {
                        // A failed read says nothing about what runs there.
                        // An empty list would end every session's status
                        // until the next read, and with it the marks of
                        // finished ones.
                        let read_at = cx.background_executor().now();
                        let running = read_running(
                            &workspace,
                            &host,
                            running_list.as_deref(),
                            |running, cx| {
                                store.update(cx, |store, cx| {
                                    store.set_host_statuses(&host, running, read_at, cx)
                                });
                            },
                            cx,
                        )
                        .await;
                        store.update(cx, |store, _| store.finish_host_read(&host, owner));
                        match running {
                            Ok((running, list)) => {
                                running_list = Some(list);
                                if is_reader
                                    && changes.registry
                                    && !follows_job_file
                                    && running.values().any(waits_for_job_file)
                                {
                                    job_file_due =
                                        Some(cx.background_executor().now() + JOB_FILE_FOLLOWS);
                                }
                                store.update(cx, |store, cx| {
                                    store.set_host_running(&host, running, read_at, cx)
                                });
                                running_listed = true;
                                running_error = None;
                            }
                            Err(error) => {
                                // Such as `claude` missing from the host's PATH.
                                if !running_listed {
                                    running_error = Some(format!("{RUNNING_LIST_ERROR}{error:#}"));
                                }
                                errors.push(error);
                            }
                        }
                    }
                }
                if let Some(due) = job_file_due {
                    wake = wake.min(due);
                }
                // Another workspace may read the host for this one, and has.
                if running_error.is_some()
                    && store.read_with(cx, |store, _| store.has_read_host(&host))
                {
                    running_error = None;
                }
                let live = store.read_with(cx, |store, _| {
                    store.host_live(&host).cloned().unwrap_or_default()
                });
                // The sessions of every agent there, which start and end the
                // listing of the folder and of the closed ones.
                let all_live = store.read_with(cx, |store, _| {
                    store.host_all_live(&host).cloned().unwrap_or_default()
                });

                if is_reader {
                    let known: HashSet<String> = store.read_with(cx, |store, _| {
                        store
                            .host_stats(&host)
                            .map(|stats| stats.keys().cloned().collect())
                            .unwrap_or_default()
                    });
                    let stale: Vec<String> = live
                        .keys()
                        .filter(|id| {
                            !known.contains(*id)
                                || changes.transcripts.contains(*id)
                                // Without change events, what Claude is doing
                                // is read again every time.
                                || watcher.is_none()
                        })
                        .cloned()
                        .collect();
                    if !stale.is_empty() {
                        details_read_at = Some(cx.background_executor().now());
                        match read_details(&workspace, &stale, cx).await {
                            Ok(read) => {
                                let mut stats = HashMap::default();
                                let mut transcripts_created = HashMap::default();
                                for (id, read) in read {
                                    if let Some(time) = read.created {
                                        transcripts_created.insert(id.clone(), time);
                                    }
                                    stats.insert(id, read.stats);
                                }
                                store.update(cx, |store, cx| {
                                    store.set_host_stats(&host, stats, transcripts_created, cx)
                                });
                            }
                            Err(error) => errors.push(error),
                        }
                    }
                }

                if let Some(listed) = listed_history.take() {
                    match listed {
                        Ok(sessions) => {
                            history = sessions;
                            history_after = now;
                            history_due = now + HISTORY_INTERVAL;
                            history_retry = HISTORY_RETRY;
                            history_listed = true;
                            history_error = None;
                            history_failures = 0;
                            shared.update(cx, |shared, _| {
                                if shared.remote_cache.remember(&folder, &history) {
                                    shared.remote_cache.save().log_err();
                                }
                            });
                        }
                        Err(error) if error.to_string() == PANEL_NOT_LOADED => {
                            history_due = now + Duration::from_secs(1);
                        }
                        Err(error) => {
                            // A list that worked once and fails now and then
                            // isn't worth a warning, but one that keeps
                            // failing leaves the folder showing old sessions.
                            history_failures += 1;
                            let message = if !history_listed {
                                Some(format!("{error:#}"))
                            } else if history_failures >= STALE_HISTORY_FAILURES {
                                Some(format!("{STALE_HISTORY_ERROR}{error:#}"))
                            } else {
                                None
                            };
                            if message.is_some() {
                                history_error = message;
                            }
                            errors.push(error);
                            history_due = now + history_retry;
                            history_retry = (history_retry * 2).min(MAX_HISTORY_RETRY);
                        }
                    }
                }

                // `live` holds the whole host, the history only this folder.
                let mut ids: Vec<String> = all_live
                    .iter()
                    .filter(|(_, session)| is_folder_session(session, &folder.root))
                    .map(|(id, _)| id.clone())
                    .collect();
                ids.sort();
                let host_stats = store.read_with(cx, |store, _| {
                    store.host_stats(&host).cloned().unwrap_or_default()
                });
                let untitled: HashMap<String, Option<String>> = ids
                    .iter()
                    .filter(|id| !history.iter().any(|session: &ClaudeSession| &session.id == *id))
                    .map(|id| {
                        // An agent without transcript tails names a session
                        // after its first message in its running record.
                        let prompt = host_stats
                            .get(id)
                            .and_then(|stats| stats.last_prompt.clone())
                            .or_else(|| all_live.get(id).and_then(|live| live.name.clone()));
                        (id.clone(), prompt)
                    })
                    .collect();
                let untitled_changed = untitled.iter().any(|(id, prompt)| {
                    untitled_prompts
                        .get(id)
                        .is_some_and(|before| before != prompt)
                });
                untitled_prompts = untitled;
                if ids != running_ids || untitled_changed {
                    history_wanted = true;
                }
                running_ids = ids;
                let someone_is_here = lists_have_a_reader(
                    recent_projects::disconnected_overlay::user_is_present(),
                    *LAST_COMMAND.lock(),
                    Instant::now(),
                );
                let history_wait =
                    history_list_wait(history_wanted, history_due, now, someone_is_here);
                if !history_listing && history_wait.is_none() {
                    if history_wanted {
                        history_after = cx.background_executor().now();
                    }
                    history_listing = true;
                    history_wanted = false;
                    _history_task = Some(cx.spawn({
                        let store = store.clone();
                        let shared = shared.clone();
                        let folder = RemoteFolder {
                            host: folder.host.clone(),
                            root: folder.root.clone(),
                            options: folder.options.clone(),
                        };
                        let history_tx = history_tx.clone();
                        async move |cx| {
                            let listed =
                                list_folder(&folder, history_after, &store, &shared, cx).await;
                            history_tx.unbounded_send(listed).ok();
                        }
                    }));
                }
                if !history_listing {
                    wake = wake.min(now + history_wait.unwrap_or_default());
                }

                remember_creation(&mut created, &history, &live);
                store.update(cx, |store, cx| {
                    store.set_remote_sessions(owner, folder.key(), history.clone(), &created, cx);
                    // After the list is in the store: a saved tab whose
                    // session isn't listed then is gone.
                    if history_listed {
                        store.set_folder_listed(owner, cx);
                    }
                });
                let error = running_error.clone().or_else(|| history_error.clone());
                if error != shown_error {
                    shown_error = error.clone();
                    store.update(cx, |store, cx| store.set_remote_history_error(owner, error, cx));
                }
                // Folders on this host that no window has open show what was
                // listed when one last was. The host's reader lists them
                // too: when a session on the host starts or ends, and every
                // so often.
                let mut host_running_ids: Vec<String> = all_live.keys().cloned().collect();
                host_running_ids.sort();
                let closed_wait = history_list_wait(
                    host_running_ids != closed_running_ids,
                    closed_due,
                    now,
                    someone_is_here,
                );
                if is_reader && !closed_refreshing.get() && closed_wait.is_none() {
                    closed_running_ids = host_running_ids;
                    closed_due = now + HISTORY_INTERVAL;
                    closed_refreshing.set(true);
                    _closed_refresh = Some(cx.spawn({
                        let host = folder.host.clone();
                        let store = store.clone();
                        let shared = shared.clone();
                        let closed_refreshing = closed_refreshing.clone();
                        async move |cx| {
                            refresh_closed_folders(&host, &store, &shared, cx).await;
                            closed_refreshing.set(false);
                        }
                    }));
                }
                if is_reader
                    && (changes.marks || now >= marks_due)
                    && !host_is_windows(&workspace, cx).unwrap_or(true)
                {
                    marks_due = now + MARKS_INTERVAL;
                    if let Err(error) = read_marks(&workspace, &host, &store, &shared, cx).await {
                        errors.push(error);
                    }
                }
                if is_reader {
                    wake = wake.min(closed_wait.map_or(closed_due, |wait| now + wait).max(now));
                    wake = wake.min(marks_due.max(now));
                    if watcher.is_none() {
                        wake = wake.min(watch_due.max(now));
                    }
                }
                // The same failure comes back every few seconds.
                let error = errors.first().map(|error| format!("{error:#}"));
                if error.is_some() && error != last_error {
                    log::warn!(
                        "Claude sessions on {}: {}",
                        folder.host,
                        error.as_deref().unwrap_or_default()
                    );
                }
                last_error = error;
            } else {
                // What was listed counts since the project connected, and
                // is listed again as soon as it is back.
                running_listed = false;
                running_list = None;
                history_listed = false;
                history_wanted = true;
            }

            changes = Changes::default();
            // Waiting no time at all would spin when a due read keeps failing
            // to start.
            let wait = wake
                .saturating_duration_since(cx.background_executor().now())
                .max(DEBOUNCE);
            let mut timeout = cx.background_executor().timer(wait).fuse();
            futures::select_biased! {
                change = changes_rx.next() => {
                    let Some(change) = change else { break };
                    changes.merge(change);
                    // What comes meanwhile is read with it. A change of a
                    // status or of the marks ends the wait for the next
                    // read of transcripts.
                    let soon = |changes: &Changes| {
                        if changes.registry {
                            Some(STATUS_DEBOUNCE)
                        } else if changes.marks {
                            Some(DEBOUNCE)
                        } else {
                            None
                        }
                    };
                    let now = cx.background_executor().now();
                    let mut due = match soon(&changes) {
                        Some(wait) => now + wait,
                        None => details_read_at
                            .map_or(now, |read_at| read_at + TRANSCRIPT_INTERVAL)
                            .max(now + DEBOUNCE),
                    };
                    // The read for a job file doesn't wait for transcripts.
                    if let Some(job_file_due) = job_file_due {
                        due = due.min(job_file_due.max(now + STATUS_DEBOUNCE));
                    }
                    let mut closed = false;
                    loop {
                        let wait = due.saturating_duration_since(cx.background_executor().now());
                        if wait.is_zero() {
                            break;
                        }
                        let mut timer = cx.background_executor().timer(wait).fuse();
                        futures::select_biased! {
                            change = changes_rx.next() => {
                                let Some(change) = change else {
                                    closed = true;
                                    break;
                                };
                                let was_soon = soon(&changes);
                                changes.merge(change);
                                if let Some(wait) = soon(&changes)
                                    && was_soon != Some(wait)
                                {
                                    due = due.min(cx.background_executor().now() + wait);
                                }
                            }
                            _ = timer => break,
                        }
                    }
                    if closed {
                        break;
                    }
                }
                listed = history_rx.next() => {
                    history_listing = false;
                    listed_history = listed;
                }
                _ = host_rx.next() => {
                    while host_rx.try_recv().is_ok() {}
                }
                _ = timeout => {}
            }
        }
        drop(watcher);
    });
    cx.spawn(async move |_| {
        futures::join!(claude, other_agents);
    })
}

/// When a list of a folder's earlier sessions that is wanted, or due at
/// `due`, starts: `None` for now, else how long the loop of [`watch`] waits
/// before it looks again. The list is for someone who looks at the sidebar,
/// so it waits while nobody uses this Mac, and the loop looks again every
/// `POLL_INTERVAL`. A Mac that wakes for maintenance with its lid closed
/// connects again too, and each list then starts Claude's adapter again, as
/// it exits with the connection: in the day up to 2026-11-18 the MacBook
/// connected its 9 projects again 85 times, 4 or 5 times an hour all night,
/// 75 of them with no action in the sidebar within 2 minutes, and those 75
/// had 374 of the day's 443 adapter starts and 99 of its 141 lists that
/// didn't come in time.
fn history_list_wait(
    wanted: bool,
    due: Instant,
    now: Instant,
    someone_is_here: bool,
) -> Option<Duration> {
    let wait = if wanted {
        Duration::ZERO
    } else {
        due.saturating_duration_since(now)
    };
    if !wait.is_zero() {
        Some(wait)
    } else if someone_is_here {
        None
    } else {
        Some(POLL_INTERVAL)
    }
}

/// When the last `zed claude` command came, see [`lists_have_a_reader`].
static LAST_COMMAND: parking_lot::Mutex<Option<Instant>> = parking_lot::Mutex::new(None);

/// Notes that a `zed claude` command came to this Zed.
pub(crate) fn note_command() {
    *LAST_COMMAND.lock() = Some(Instant::now());
}

/// Whether the lists of earlier sessions have someone to read them
/// ([`history_list_wait`]): someone used this Mac in the last minute, or a
/// `zed claude` command came in the last minute, as from a script that
/// drives this Zed over ssh, which is no input at the Mac. Without that a
/// Mac nobody sits at kept the lists from before its connection came back,
/// so `zed claude ls` there left out a session that started and ended
/// since, and `zed claude open` didn't find it (found in review on
/// 2026-11-19).
fn lists_have_a_reader(
    someone_is_here: bool,
    last_command: Option<Instant>,
    now: Instant,
) -> bool {
    someone_is_here
        || last_command.is_some_and(|last_command| {
            now.saturating_duration_since(last_command) < Duration::from_secs(60)
        })
}

/// How often the host's reader looks for agents other than Claude.
const DETECT_INTERVAL: Duration = Duration::from_secs(60);
/// How often it reads what runs of them, more often while some run, as
/// their status shows nowhere else.
const OTHER_RUNNING_INTERVAL: Duration = Duration::from_secs(5);
const OTHER_RUNNING_INTERVAL_BUSY: Duration = Duration::from_secs(2);

/// Reads the agents other than Claude on the host of `workspace`, while it
/// is the host's reader: whether they are installed, and what of them
/// runs. Each is read apart from Claude's sessions and from each other, so
/// a slow or failing read of one leaves the others as they are.
async fn watch_other_agents(
    workspace: WeakEntity<Workspace>,
    store: Entity<ClaudeSessionStore>,
    owner: EntityId,
    cx: &mut AsyncApp,
) {
    let agents: Vec<claude_sessions::Agent> = claude_sessions::Agent::ALL
        .into_iter()
        .filter(|agent| agent.reads_running_apart())
        .collect();
    let mut detected: HashMap<claude_sessions::Agent, Instant> = HashMap::default();
    let mut connected_host: Option<String> = None;
    loop {
        let Ok(folder) = workspace.read_with(cx, |workspace, cx| remote_folder(workspace, cx))
        else {
            break;
        };
        let connected = workspace
            .read_with(cx, |workspace, cx| {
                workspace
                    .project()
                    .read(cx)
                    .remote_connection_state(cx)
                    .is_some_and(is_up)
            })
            .unwrap_or(false);
        let host = folder.filter(|_| connected).map(|folder| folder.host);
        if host != connected_host {
            // A connection that came back looks again at once.
            detected.clear();
            connected_host = host.clone();
        }
        let mut busy = false;
        if let Some(host) = host
            && store.read_with(cx, |store, _| store.host_reader(&host) == Some(owner))
            && host_is_windows(&workspace, cx).is_ok_and(|windows| !windows)
        {
            for agent in &agents {
                let now = cx.background_executor().now();
                if detected
                    .get(agent)
                    .is_none_or(|at| now.saturating_duration_since(*at) >= DETECT_INTERVAL)
                {
                    detected.insert(*agent, now);
                    // One that is on every host other than Windows needs no
                    // look.
                    let found = if agent.needs_detection() {
                        agent_driver::detect(*agent, &workspace, cx).await
                    } else {
                        Ok(true)
                    };
                    match found {
                        Ok(found) => store.update(cx, |store, cx| {
                            store.set_installed(Some(&host), *agent, found, cx)
                        }),
                        Err(error) => {
                            log::warn!("Couldn't look for {} on {host}: {error:#}", agent.label())
                        }
                    }
                }
                if !store.read_with(cx, |store, _| store.is_installed(Some(&host), *agent)) {
                    continue;
                }
                let read_at = cx.background_executor().now();
                match agent_driver::read_running(*agent, &workspace, &host, cx).await {
                    Ok(live) => {
                        busy |= !live.is_empty();
                        store.update(cx, |store, cx| {
                            store.set_agent_running(&host, *agent, live, read_at, cx)
                        });
                    }
                    Err(error) => {
                        log::debug!("Couldn't read {} on {host}: {error:#}", agent.label());
                        store.update(cx, |store, cx| {
                            store.note_failed_agent_read(&host, *agent, cx)
                        });
                    }
                }
            }
        }
        let wait = if busy {
            OTHER_RUNNING_INTERVAL_BUSY
        } else {
            OTHER_RUNNING_INTERVAL
        };
        cx.background_executor().timer(wait).await;
    }
}

/// Gives sessions seen for the first time a creation time: the last change
/// for listed ones, the start for running ones.
fn remember_creation(
    created: &mut HashMap<String, SystemTime>,
    history: &[ClaudeSession],
    live: &HashMap<String, LiveSession>,
) {
    for session in history {
        created.entry(session.id.clone()).or_insert(session.created);
    }
    for (id, session) in live {
        if let Some(started) = session.started_at {
            created.entry(id.clone()).or_insert(started);
        }
    }
}

impl Changes {
    fn merge(&mut self, other: Changes) {
        self.registry |= other.registry;
        self.transcripts.extend(other.transcripts);
        self.marks |= other.marks;
    }
}

/// Has Zed's server on the host watch Claude's files, as hidden folders of
/// the project, and sends what changes in them.
/// Notes a read of the host of `workspace` in the log. The end to end tests
/// count these, as the reads must not grow with the number of projects on a
/// host (2026-10-16 every project read the whole host).
fn log_host_read(workspace: &WeakEntity<Workspace>, category: &str, cx: &AsyncApp) {
    if !log::log_enabled!(log::Level::Debug) {
        return;
    }
    let host = workspace
        .read_with(cx, |workspace, cx| {
            workspace
                .project()
                .read(cx)
                .remote_connection_options(cx)
                .map(|options| options.display_name())
        })
        .ok()
        .flatten()
        .unwrap_or_default();
    log::debug!("claude sidebar reads {category} on {host}");
}

/// Where `zed-term turn` writes how the turns of the plain Claudes it
/// keeps ended, on a host.
const TURNS_FOLDER: &str = "~/.cache/zed-claude/turns";

async fn watch_claude_files(
    workspace: &WeakEntity<Workspace>,
    changes_tx: mpsc::UnboundedSender<Changes>,
    cx: &mut AsyncApp,
) -> Result<ClaudeFilesWatch> {
    log_host_read(workspace, "watch", cx);
    let project = workspace.read_with(cx, |workspace, _| workspace.project().clone())?;
    // The server expands `~` to the home folder on the host.
    let add = |path: &'static str, cx: &mut AsyncApp| {
        project.update(cx, |project, cx| {
            project.find_or_create_worktree(path, false, cx)
        })
    };
    let (registry_folder, _) = add("~/.claude/sessions", cx).await?;
    let (transcripts_folder, _) = add("~/.claude/projects", cx).await?;
    let registry = registry_folder.read_with(cx, |worktree, _| worktree.id());
    let transcripts = transcripts_folder.read_with(cx, |worktree, _| worktree.id());
    // The marks' folder, made first, as only a folder that is there can be
    // watched. Without it the marks are read every `MARKS_INTERVAL`.
    let marks_folder = match run(
        workspace,
        "sh",
        &["-c", "mkdir -p \"$HOME/.cache/zed-claude/marks\""],
        None,
        cx,
    )
    .await
    {
        Ok(_) => add(crate::marks::FOLDER, cx)
            .await
            .map(|(folder, _)| folder)
            .log_err(),
        Err(error) => {
            log::warn!("claude sidebar couldn't make the folder of the marks: {error:#}");
            None
        }
    };
    let marks = marks_folder
        .as_ref()
        .map(|folder| folder.read_with(cx, |worktree, _| worktree.id()));
    // Where the sidebar's hooks tell how the turns of plain Claudes ended,
    // seconds after the registry file said that a turn is over: without the
    // watch the mark and the sound of a turn's end came with the next read
    // of the host, up to `RUNNING_INTERVAL` later.
    let turns_folder = match run(
        workspace,
        "sh",
        &["-c", "mkdir -p \"$HOME/.cache/zed-claude/turns\""],
        None,
        cx,
    )
    .await
    {
        Ok(_) => add(TURNS_FOLDER, cx).await.map(|(folder, _)| folder).log_err(),
        Err(error) => {
            log::warn!("claude sidebar couldn't make the folder of the turns: {error:#}");
            None
        }
    };
    let turns = turns_folder
        .as_ref()
        .map(|folder| folder.read_with(cx, |worktree, _| worktree.id()));
    let subscription = cx.update(|cx| {
        cx.subscribe(&project, move |_, event, _| {
            let project::Event::WorktreeUpdatedEntries(worktree, entries) = event else {
                return;
            };
            let changes = if *worktree == registry || Some(*worktree) == turns {
                Changes {
                    registry: true,
                    ..Changes::default()
                }
            } else if Some(*worktree) == marks {
                Changes {
                    marks: true,
                    ..Changes::default()
                }
            } else if *worktree == transcripts {
                // A transcript is `<project folder>/<session id>.jsonl`. Files
                // further down belong to subagents.
                let transcripts = entries
                    .iter()
                    .filter(|(path, _, _)| {
                        path.components().count() == 2 && path.extension() == Some("jsonl")
                    })
                    .filter_map(|(path, _, _)| path.file_stem().map(str::to_string))
                    .collect();
                Changes {
                    transcripts,
                    ..Changes::default()
                }
            } else {
                return;
            };
            changes_tx.unbounded_send(changes).ok();
        })
    });
    Ok(ClaudeFilesWatch {
        folders: [
            Some(registry_folder),
            Some(transcripts_folder),
            marks_folder,
            turns_folder,
        ]
            .into_iter()
            .flatten()
            .collect(),
        _subscription: subscription,
    })
}

/// Reads the marks on `host`, the host of `workspace`, for every window, and
/// first puts there the marks this Mac kept for that host's sessions and
/// folders in its own file, from before the host kept them or while no
/// window was connected to it.
async fn read_marks(
    workspace: &WeakEntity<Workspace>,
    host: &str,
    store: &Entity<ClaudeSessionStore>,
    shared: &Entity<crate::SharedState>,
    cx: &mut AsyncApp,
) -> Result<()> {
    let own = store.read_with(cx, |store, _| {
        let sessions: HashSet<String> = store
            .sessions()
            .iter()
            .filter(|session| session.host.as_deref() == Some(host))
            .map(|session| session.id.clone())
            .chain(store.host_all_live(host).into_iter().flatten().map(|(id, _)| id.clone()))
            .collect();
        let folders: HashSet<PathBuf> = store
            .sessions()
            .iter()
            .filter(|session| session.host.as_deref() == Some(host))
            .map(|session| claude_sessions::project_folder(&session.cwd))
            .collect();
        (sessions, folders)
    });
    let local = shared.read_with(cx, |shared, _| shared.local_marks());
    let moving = crate::marks::Marks {
        hidden_sessions: local.hidden_sessions.intersection(&own.0).cloned().collect(),
        pinned_sessions: local.pinned_sessions.intersection(&own.0).cloned().collect(),
        hidden_projects: local.hidden_projects.intersection(&own.1).cloned().collect(),
        pinned_projects: local.pinned_projects.intersection(&own.1).cloned().collect(),
        forks: local.forks.intersection(&own.0).cloned().collect(),
        forked_from: local
            .forked_from
            .iter()
            .filter(|(fork, _)| own.0.contains(*fork))
            .map(|(fork, original)| (fork.clone(), original.clone()))
            .collect(),
        session_files: local
            .session_files
            .iter()
            .filter(|(session, _)| own.0.contains(*session))
            .map(|(session, path)| (session.clone(), path.clone()))
            .collect(),
        seen: HashMap::default(),
        used: HashMap::default(),
    };
    if !moving.is_empty() {
        crate::marks::merge(workspace, &moving, cx).await?;
        log::info!(
            "claude sidebar put {} marks of this Mac on {host}",
            moving.marks().len()
        );
        shared.update(cx, |shared, _| {
            for mark in moving.marks() {
                shared.change_local_mark(&mark, true);
            }
            shared.saved.save().log_err();
        });
    }
    let marks = crate::marks::read(workspace, cx).await?;
    let changed = shared.read_with(cx, |shared, _| shared.host_marks.get(host) != Some(&marks));
    if !changed {
        return Ok(());
    }
    let (gone, forks) = shared.update(cx, |shared, cx| {
        let gone = shared.set_host_marks(host, marks);
        let notifications: Vec<_> = gone
            .iter()
            .flat_map(|id| shared.notifications.remove(id).unwrap_or_default())
            .collect();
        cx.notify();
        (notifications, shared.marks.fork_originals())
    });
    cx.update(|cx| crate::close_notifications(gone, cx));
    store.update(cx, |store, cx| store.set_forks(forks, cx));
    Ok(())
}

/// `claude agents` tells which sessions run on `host`, the host of
/// `workspace`, in any folder, and their registry files what each is doing,
/// as on this machine. Without the registry files every status would be
/// wrong, so the read fails then too.
async fn running_sessions(
    workspace: &WeakEntity<Workspace>,
    host: &str,
    cx: &mut AsyncApp,
) -> Result<HashMap<String, LiveSession>> {
    let (live, _) = read_running(workspace, host, None, |_, _| {}, cx).await?;
    Ok(live)
}

/// Whether the session's turn ended while its job file still tells of a
/// running one, see `JOB_FILE_FOLLOWS`.
fn waits_for_job_file(live: &LiveSession) -> bool {
    live.status == LiveStatus::Idle
        && live
            .job
            .as_ref()
            .is_some_and(|job| job.tempo.as_deref() == Some("active"))
}

/// Which sessions run on the host, and the list `claude agents --json`
/// printed. The registry files, which hold each session's status, are read
/// in a fraction of the time `claude` takes to start (45 ms and 135 ms on
/// the devbox, 2026-11-12), so `early` gets the sessions of `earlier_list`,
/// the list of the read before, with the statuses of now, ahead of the new
/// list ([`claude_sessions::parse_early_statuses`] tells when not).
async fn read_running(
    workspace: &WeakEntity<Workspace>,
    host: &str,
    earlier_list: Option<&[u8]>,
    early: impl FnOnce(HashMap<String, LiveSession>, &mut AsyncApp),
    cx: &mut AsyncApp,
) -> Result<(HashMap<String, LiveSession>, Vec<u8>)> {
    log::debug!("claude sidebar reads running list on {host}");
    let args = ["agents", "--json"];
    let mut registry_cx = cx.clone();
    let (list, registry) = futures::join!(run(workspace, "claude", &args, None, cx), async {
        let registry = read_registry(workspace, &mut registry_cx).await;
        if let (Ok(registry), Some(earlier_list)) = (&registry, earlier_list)
            && let Some(live) = claude_sessions::parse_early_statuses(earlier_list, registry, host)
        {
            early(live, &mut registry_cx);
        }
        registry
    });
    let registry = registry.context("couldn't read Claude's registry files")?;
    let list = list?;
    let live = claude_sessions::parse_running_sessions(&list, &registry, host)?;
    Ok((live, list))
}

/// The folder a session last in `cwd` on the host of `workspace` can start
/// in: `cwd`, or its project's folder once `cwd` is gone, such as a worktree
/// removed after a merge. Claude finds the session by its id from there.
pub(crate) async fn existing_folder(
    workspace: &WeakEntity<Workspace>,
    cwd: &Path,
    cx: &mut AsyncApp,
) -> Result<PathBuf> {
    let folder = claude_sessions::project_folder(cwd);
    if folder == cwd {
        return Ok(folder);
    }
    log_host_read(workspace, "folder check", cx);
    let path = cwd.to_string_lossy();
    // The check prints its answer, so a command that didn't get to run, as
    // while the connection drops, isn't taken for a worktree that's gone.
    let output = if host_is_windows(workspace, cx)? {
        // PowerShell reads a script on stdin in the console's code page, so
        // the path goes in as base64.
        let script = format!(
            "$path = [Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('{}')); \
             if (Test-Path -LiteralPath $path -PathType Container) {{ 'yes' }} else {{ 'no' }}\n",
            base64::engine::general_purpose::STANDARD.encode(path.as_bytes())
        );
        run(
            workspace,
            "powershell",
            &["-NoProfile", "-NonInteractive", "-Command", "-"],
            Some(&script),
            cx,
        )
        .await?
    } else {
        let script = "[ -d \"$1\" ] && echo yes || echo no";
        run(workspace, "sh", &["-c", script, "sh", &path], None, cx).await?
    };
    match last_line(&output).as_str() {
        "yes" => Ok(cwd.to_path_buf()),
        "no" => Ok(folder),
        other => anyhow::bail!("checking for {path} on the host printed {other:?}"),
    }
}

/// What a folder is on its host, for a click that would open it as a
/// project.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FolderOnHost {
    There,
    /// The home folder there, which Zed would read in full as a project.
    Home,
    Gone,
}

/// What `folder` is on the host of `workspace`: there, the home folder, or
/// gone. The check prints its answer, as the one of [`existing_folder`].
pub(crate) async fn folder_on_host(
    workspace: &WeakEntity<Workspace>,
    folder: &Path,
    cx: &mut AsyncApp,
) -> Result<FolderOnHost> {
    log_host_read(workspace, "folder check", cx);
    let path = folder.to_string_lossy();
    let output = if host_is_windows(workspace, cx)? {
        // The path goes in as base64, see `existing_folder`.
        let script = format!(
            "$path = [Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('{}')); \
             if (-not (Test-Path -LiteralPath $path -PathType Container)) {{ 'gone' }} \
             elseif ((Resolve-Path -LiteralPath $path).Path.TrimEnd('\\') -eq \
             (Resolve-Path -LiteralPath $HOME).Path.TrimEnd('\\')) {{ 'home' }} else {{ 'there' }}\n",
            base64::engine::general_purpose::STANDARD.encode(path.as_bytes())
        );
        run(
            workspace,
            "powershell",
            &["-NoProfile", "-NonInteractive", "-Command", "-"],
            Some(&script),
            cx,
        )
        .await?
    } else {
        let script = "if [ ! -d \"$1\" ]; then echo gone; \
                      elif [ \"$(cd \"$1\" && pwd -P)\" = \"$(cd && pwd -P)\" ]; then echo home; \
                      else echo there; fi";
        run(workspace, "sh", &["-c", script, "sh", &path], None, cx).await?
    };
    match last_line(&output).as_str() {
        "there" => Ok(FolderOnHost::There),
        "home" => Ok(FolderOnHost::Home),
        "gone" => Ok(FolderOnHost::Gone),
        other => anyhow::bail!("checking for {path} on the host printed {other:?}"),
    }
}

/// Whether a Claude session runs in `folder` on its host.
pub(crate) async fn runs_session_in(
    workspace: &WeakEntity<Workspace>,
    folder: &RemoteFolder,
    cx: &mut AsyncApp,
) -> Result<bool> {
    let live = running_sessions(workspace, &folder.host, cx).await?;
    Ok(live
        .values()
        .any(|session| is_folder_session(session, &folder.root)))
}

/// Whether `session` belongs to the project in `root`: it runs there, or in
/// one of the worktrees Claude made there. A folder below `root` is a project
/// of its own.
fn is_folder_session(session: &LiveSession, root: &Path) -> bool {
    claude_sessions::project_folder(&session.cwd) == root
}

/// The registry files in `~/.claude/sessions` on the host, one per line,
/// each one with a job id followed by a line of its job file's fields
/// ([`claude_sessions::parse_running_sessions`]).
async fn read_registry(workspace: &WeakEntity<Workspace>, cx: &mut AsyncApp) -> Result<Vec<u8>> {
    if host_is_windows(workspace, cx)? {
        run(
            workspace,
            "powershell",
            &["-NoProfile", "-NonInteractive", "-Command", "-"],
            Some(&read_registry_powershell()),
            cx,
        )
        .await
    } else {
        run(workspace, "sh", &[], Some(READ_REGISTRY_SH), cx).await
    }
}

/// A job file is a few KB of which a handful of fields count, and the host
/// is read every few seconds, so only those go: their lines as the file has
/// them, joined into one object. One `awk` reads every file, whatever the
/// number of sessions: before 2026-11-19 the script ran `tr`, `sed`, `grep`
/// and `paste` for each registry file, 76 processes and 21 ms of CPU every
/// 5 seconds for the 20 sessions of a test host, and 226 processes and 62
/// ms for 60. A file that goes while the script runs is passed over.
const READ_REGISTRY_SH: &str = r#"export LC_ALL=C
for file in "$HOME"/.claude/sessions/*.json; do
  [ -f "$file" ] && printf '%s\n' "$file"
done | awk -v jobs="$HOME/.claude/jobs" '
{
  path = $0; text = ""
  while ((getline line < path) > 0) text = text line
  close(path)
  if (text == "") next
  print text
  if (!match(text, /"jobId":"[0-9a-zA-Z_-]+"/)) next
  job = substr(text, RSTART + 9, RLENGTH - 10)
  state = jobs "/" job "/state.json"
  fields = ""
  while ((got = (getline line < state)) > 0) {
    while (match(line, /"(state|tempo|needs|detail|updatedAt)": *"([^"\\]|\\.)*"/)) {
      fields = fields (fields == "" ? "" : ",") substr(line, RSTART, RLENGTH)
      line = substr(line, RSTART + RLENGTH)
    }
  }
  close(state)
  # Only a job file that is there has a line.
  if (got == 0) printf "job\t%s\t{%s}\n", job, fields
}'
# The plain Claudes `zed-term` keeps, from its state files, and what the
# sidebar's hooks wrote about the latest turn of each. A state file stays
# when the host goes down, and after the boot another process can have the
# pid it names, so a line comes only where the keeper it names is above
# that process: its parent, or further up, as Claude starts itself again as
# a child of its process when you turn on Code Mode in its first dialog.
for state in "$HOME"/.cache/zed-term/claude/*; do
  [ -f "$state" ] || continue
  {
    ps -eo pid=,ppid=
    for state in "$HOME"/.cache/zed-term/claude/*; do
      [ -f "$state" ] && printf '%s\n' "$state"
    done
  } | awk -v turns="$HOME/.cache/zed-claude/turns" '
  !/^\// { parent[$1] = $2; next }
  {
    path = $0; name = path; sub(/.*\//, "", name)
    # Beside a state file are its lock, the environment and files being
    # written.
    if (name ~ /\./) next
    pid = ""; keeper = ""; session = ""
    while ((getline line < path) > 0) {
      at = index(line, "="); key = substr(line, 1, at - 1); value = substr(line, at + 1)
      if (key == "pid") pid = value
      else if (key == "keeper") keeper = value
      else if (key == "session") session = value
    }
    close(path)
    if (pid !~ /^[1-9][0-9]*$/) next
    above = pid
    for (level = 0; level < 4 && above != keeper && (above in parent); level++) above = parent[above]
    if (above != keeper) next
    printf "kept\t%s\t%s\t%s\n", name, pid, keeper
    if (session !~ /^[0-9a-zA-Z-]+$/) next
    turn = turns "/" session; text = ""
    while ((getline line < turn) > 0) text = text line
    close(turn)
    if (text != "") printf "turn\t%s\t%s\n", session, text
  }'
  break
done
"#;

fn read_registry_powershell() -> String {
    format!(
        "{UTF8_OUTPUT}Get-ChildItem (Join-Path $HOME '.claude\\sessions') -Filter *.json -ErrorAction SilentlyContinue | \
         ForEach-Object {{ $text = [System.IO.File]::ReadAllText($_.FullName) -replace '\\r?\\n', ' '; [Console]::Out.WriteLine($text); \
         try {{ $job = ($text | ConvertFrom-Json).jobId }} catch {{ $job = $null }}; \
         $state = Join-Path $HOME (Join-Path '.claude\\jobs' (Join-Path \"$job\" 'state.json')); \
         if ($job -and (Test-Path -LiteralPath $state)) {{ try {{ $j = [System.IO.File]::ReadAllText($state) | ConvertFrom-Json; \
         $fields = @{{ state = $j.state; tempo = $j.tempo; needs = $j.needs; detail = $j.detail; updatedAt = $j.updatedAt }}; \
         [Console]::Out.WriteLine(\"job`t$job`t\" + ($fields | ConvertTo-Json -Compress)) }} catch {{}} }} }}\n"
    )
}

/// What the end of a running session's transcript tells, and when the
/// transcript was created, which the adapter's list doesn't say.
struct Details {
    stats: SessionStats,
    created: Option<SystemTime>,
}

/// Reads the end of the transcripts of the sessions `ids` on the host.
async fn read_details(
    workspace: &WeakEntity<Workspace>,
    ids: &[String],
    cx: &mut AsyncApp,
) -> Result<HashMap<String, Details>> {
    // The ids go into a script, so only ones shaped like Claude's are used.
    let ids: Vec<&str> = ids
        .iter()
        .map(String::as_str)
        .filter(|id| is_session_id(id))
        .collect();
    if ids.is_empty() {
        return Ok(HashMap::default());
    }
    log_host_read(workspace, &format!("transcript ends of {}", ids.len()), cx);
    let output = if host_is_windows(workspace, cx)? {
        let ids = ids
            .iter()
            .map(|id| format!("'{id}'"))
            .collect::<Vec<_>>()
            .join(",");
        // One line, as PowerShell reading commands from stdin runs a block
        // only once it ends.
        let script = format!(
            "$ProgressPreference = 'SilentlyContinue'; foreach ($id in @({ids})) {{ \
             $file = Get-ChildItem -Path (Join-Path $HOME ('.claude\\projects\\*\\' + $id + '.jsonl')) -File -ErrorAction SilentlyContinue | Select-Object -First 1; \
             if (-not $file) {{ continue }}; \
             $stream = [System.IO.File]::Open($file.FullName, 'Open', 'Read', 'ReadWrite'); \
             $start = [Math]::Max(0, $stream.Length - {TAIL_BYTES}); \
             [void]$stream.Seek($start, 'Begin'); \
             $buffer = New-Object byte[] ($stream.Length - $start); \
             $read = $stream.Read($buffer, 0, $buffer.Length); \
             $stream.Close(); \
             $created = [DateTimeOffset]::new($file.CreationTimeUtc).ToUnixTimeMilliseconds(); \
             [Console]::Out.WriteLine($id + [char]9 + $start + [char]9 + $created + [char]9 + [Convert]::ToBase64String($buffer, 0, $read)) }}\n"
        );
        run(
            workspace,
            "powershell",
            &["-NoProfile", "-NonInteractive", "-Command", "-"],
            Some(&script),
            cx,
        )
        .await?
    } else {
        let script = format!(
            r#"for id in {ids}; do
  for file in "$HOME"/.claude/projects/*/"$id".jsonl; do
    [ -f "$file" ] || continue
    size=$(wc -c < "$file" | tr -d ' ')
    start=$((size > {TAIL_BYTES} ? size - {TAIL_BYTES} : 0))
    # Birth time in seconds on Linux, then macOS; 0 where unknown.
    created=$(stat -c %W "$file" 2>/dev/null || stat -f %B "$file" 2>/dev/null || echo 0)
    printf '%s\t%s\t%s000\t' "$id" "$start" "$created"
    tail -c {WINDOW_BYTES} "$file" \
      | grep -v -e '"type":"prompt_snapshot"' -e '^{{"type":"api-request-blob"' -e '^{{"type":"api-request-shape"' \
      | tail -c {TAIL_BYTES} | base64 | tr -d '\n'
    printf '\n'
    break
  done
done
"#,
            ids = ids.join(" ")
        );
        run(workspace, "sh", &[], Some(&script), cx).await?
    };
    // Off the thread that draws: each end is 64 KB of records to decode and
    // read, and many sessions can change at once.
    Ok(cx
        .background_spawn(async move {
            String::from_utf8_lossy(&output)
                .lines()
                .filter_map(|line| {
                    let mut fields = line.trim_end().split('\t');
                    let id = fields.next()?;
                    let start: u64 = fields.next()?.parse().ok()?;
                    let created = fields
                        .next()?
                        .parse::<u64>()
                        .ok()
                        .filter(|millis| *millis > 0)
                        .map(|millis| SystemTime::UNIX_EPOCH + Duration::from_millis(millis));
                    let tail = base64::engine::general_purpose::STANDARD
                        .decode(fields.next()?)
                        .ok()?;
                    let stats = claude_sessions::stats_from_tail(&tail, start == 0);
                    Some((id.to_string(), Details { stats, created }))
                })
                .collect()
        })
        .await)
}

pub(crate) fn host_is_windows(workspace: &WeakEntity<Workspace>, cx: &mut AsyncApp) -> Result<bool> {
    workspace.read_with(cx, |workspace, cx| {
        let client = workspace
            .project()
            .read(cx)
            .remote_client()
            .context("the project is not on a remote host")?;
        anyhow::Ok(client.read(cx).remote_platform().os.is_windows())
    })?
}

/// Starts a PowerShell script whose output has text from Claude's files,
/// such as folder and session names, which the console's code page would
/// garble.
pub(crate) const UTF8_OUTPUT: &str = "try { [Console]::OutputEncoding = [Text.Encoding]::UTF8 } catch {}; ";

/// The script that shows a session in a terminal on a Windows host, and the
/// one for other hosts and this machine.
const ATTACH_POWERSHELL: &str = include_str!("attach.ps1");
pub(crate) const ATTACH_SH: &str = include_str!("attach.sh");
pub(crate) const READY_SH: &str = include_str!("ready.sh");
/// The script that starts a plain Claude under `zed-term`, see `launch.sh`.
pub(crate) const LAUNCH_SH: &str = include_str!("launch.sh");

/// The variable that names the file of [`LAUNCH_SH`] to `attach.sh` and
/// `ready.sh`: its name among the sidebar's files on a host, or its path on
/// this machine. Where it is set, with `zed-term`'s, they start a plain
/// Claude.
pub(crate) const LAUNCH_VARIABLE: &str = "ZED_CLAUDE_LAUNCH=";

/// The file of [`LAUNCH_SH`] on this machine, written when it differs.
pub(crate) fn local_launch_file() -> Result<PathBuf> {
    let dir = std::env::temp_dir().join("zed-claude-preview");
    std::fs::create_dir_all(&dir)?;
    let file = dir.join("launch.sh");
    crate::write_shell_file(&file, LAUNCH_SH)?;
    Ok(file)
}

/// The terminal title `attach.ps1` sets while it shows the conversation
/// because another terminal took the session over.
pub(crate) const WATCHING_TITLE: &str = "claude (watching)";

/// The terminal title the attach scripts set as they start a session that
/// didn't run: the tab's box says that Claude starts from then on, until
/// Claude's input row shows (`ClaudeInput::starting`).
pub(crate) const STARTING_TITLE: &str = "claude (starting)";

/// Keeps `content` in a file on the SSH host of `workspace` and gives its
/// name in `~/.cache/zed-sidebar` (see `remote::host_files`): the
/// sidebar's start scripts go there, and a command names its file, which
/// keeps its command line short.
pub(crate) async fn host_file(
    workspace: &WeakEntity<Workspace>,
    label: &str,
    content: String,
    cx: &mut AsyncApp,
) -> Result<String> {
    let (name, put) = workspace.read_with(cx, |workspace, cx| {
        let client = workspace
            .project()
            .read(cx)
            .remote_client()
            .context("the project is not on a remote host")?;
        anyhow::Ok(client.read(cx).host_file(label, content, cx))
    })??;
    put.await?;
    Ok(name)
}

/// Whether `script`, the `sh -c` script of a tab, runs `label`'s file
/// (see [`::remote::host_files::host_file_command`]).
#[cfg(test)]
pub(crate) fn runs_host_file(script: &str, label: &str) -> bool {
    script.starts_with("exec sh \"$HOME/.cache/zed-sidebar/") && script.contains(&format!("/{label}-"))
}

/// The program and arguments that run `script` on the host of `workspace`
/// with `script_args`, from a file there under `label`: `sh -c <the
/// command that runs the file> sh <script_args>`. Zed puts the tab's
/// environment in a file there too.
pub(crate) async fn script_on_host(
    workspace: &WeakEntity<Workspace>,
    label: &str,
    script: &str,
    script_args: &[String],
    cx: &mut AsyncApp,
) -> Result<(String, Vec<String>)> {
    let file = host_file(workspace, label, script.to_string(), cx).await?;
    let mut args = vec![
        "-c".to_string(),
        ::remote::host_files::host_file_command(None, &file),
        "sh".to_string(),
    ];
    args.extend_from_slice(script_args);
    Ok(("sh".into(), args))
}

/// The program and arguments that run the attach script on the host of
/// `workspace` with `script_args`, see `attach.sh`.
/// Whether the attach script takes `script_args`: `new`, `new <id>` with
/// the id of the new session, which is also the name of one started ahead
/// (see [`start_ready_session`]), `open <id>` (with `take` after it, to take
/// the session from the other Zed tabs that show it, which only `attach.sh`
/// takes) or `fork <id>`, with the copy's id after it. The ids go into a
/// script, and their first 8 characters name them.
pub(crate) fn valid_script_args(script_args: &[String]) -> bool {
    let id_ok = |id: &str| is_session_id(id) && id.len() >= 8;
    match script_args {
        [mode] => mode == "new",
        [mode, name] if mode == "new" => uuid::Uuid::parse_str(name).is_ok(),
        [mode, id] => (mode == "open" || mode == "fork") && id_ok(id),
        [mode, id, copy] if mode == "fork" => id_ok(id) && uuid::Uuid::parse_str(copy).is_ok(),
        [mode, id, take] => {
            mode == "open" && id_ok(id) && matches!(take.as_str(), "take" | "again" | "reopen" | "back")
        }
        _ => false,
    }
}

/// Starts a new Claude session in `folder` on the host of `workspace`, or
/// on this machine for a project here, before a click asks for one, under
/// `name`, which the click's tab takes it by (`new <name>`), and returns
/// its job. `ready.sh` ends it when no tab took it within `limit`. With
/// `zed-term` there its `claude attach` starts too, at `size` (columns,
/// lines, and the width and height in pixels) when a tab's size is known.
/// The session gets the environment a tab of Zed gives it. None when
/// nothing started: a plain Claude needs the size, and without a tab that
/// has one the click starts the session.
pub(crate) async fn start_ready_session(
    workspace: &WeakEntity<Workspace>,
    folder: &Path,
    name: &str,
    limit: Duration,
    size: Option<[u32; 4]>,
    cx: &mut AsyncApp,
) -> Result<Option<String>> {
    let here = workspace.read_with(cx, |workspace, cx| workspace.project().read(cx).is_local())?;
    anyhow::ensure!(
        here || !host_is_windows(workspace, cx)?,
        "no session is started ahead on a Windows host"
    );
    let keeper = if here {
        crate::terminal_driver::local_keeper(cx).await
    } else {
        crate::terminal_driver::keeper_on_host(workspace, cx).await
    }
    .unwrap_or_default();
    let mut environment = cx.update(|cx| {
        use settings::Settings as _;
        terminal::terminal_settings::TerminalSettings::get_global(cx)
            .env
            .clone()
    });
    let version = cx.update(|cx| release_channel::AppVersion::global(cx));
    terminal::insert_zed_terminal_env(&mut environment, &version);
    // With `zed-term` there, the session is a plain Claude, which its
    // launcher starts.
    if !keeper.is_empty() {
        let launcher = if here {
            cx.background_spawn(async { local_launch_file() })
                .await?
                .to_string_lossy()
                .into_owned()
        } else {
            host_file(workspace, "launch-claude", LAUNCH_SH.to_string(), cx).await?
        };
        environment.insert(
            LAUNCH_VARIABLE.trim_end_matches('=').to_string(),
            launcher,
        );
    }
    let mut args: Vec<String> = environment
        .iter()
        .filter(|(name, _)| {
            !name.is_empty()
                && name
                    .chars()
                    .all(|character| character.is_ascii_alphanumeric() || character == '_')
        })
        .map(|(name, value)| format!("{name}={value}"))
        .collect();
    args.extend(["sh".into(), "-c".into(), READY_SH.into(), "sh".into()]);
    args.push(folder.to_string_lossy().into_owned());
    args.push(name.to_string());
    args.push(limit.as_secs().to_string());
    args.push(keeper);
    args.extend(size.unwrap_or_default().map(|number| number.to_string()));
    args.push(crate::terminal_driver::scrollback_lines(cx).to_string());
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let output = if here {
        run_here(workspace, folder, "env", &args, cx).await?
    } else {
        run(workspace, "env", &args, None, cx).await?
    };
    let line = last_line(&output);
    // A plain Claude needs the size of the tab it will show in.
    if line == "ready none" {
        return Ok(None);
    }
    line.strip_prefix("ready ")
        .filter(|job| {
            // A background job's id, or the id a plain Claude was given.
            (job.len() == 8 && job.chars().all(|character| character.is_ascii_hexdigit()))
                || *job == name
        })
        .map(|job| Some(job.to_string()))
        .with_context(|| {
            format!(
                "starting a session ahead printed {:?}",
                String::from_utf8_lossy(&output)
            )
        })
}

/// The variable that names a session's worktree to `attach.sh`.
const WORKTREE_VARIABLE: &str = "ZED_CLAUDE_FOLDER=";

/// `worktree` is the session's folder when that is a worktree Claude made
/// in the project's folder, where the tab starts: the script goes there
/// while it is still there. `previous` is what the tab ran before its
/// connection dropped, if it did, whose worktree the tab keeps.
pub(crate) async fn attach_command(
    workspace: &WeakEntity<Workspace>,
    script_args: &[String],
    worktree: Option<&Path>,
    previous: &[String],
    cx: &mut AsyncApp,
) -> Result<(String, Vec<String>)> {
    anyhow::ensure!(
        valid_script_args(script_args),
        "the attach script doesn't take {script_args:?}"
    );
    if !host_is_windows(workspace, cx)? {
        // With `zed-term` on the host, it keeps the session: a plain
        // Claude, which the launcher starts, or the `claude attach` of a
        // background job from before.
        let mut env = crate::terminal_driver::keeper_env(workspace, previous, cx).await;
        if !env.is_empty() {
            let launcher = host_file(workspace, "launch-claude", LAUNCH_SH.to_string(), cx).await?;
            env.push(format!("{LAUNCH_VARIABLE}{launcher}"));
        }
        env.extend(match worktree {
            Some(worktree) => Some(format!("{WORKTREE_VARIABLE}{}", worktree.to_string_lossy())),
            None => previous
                .iter()
                .find(|arg| arg.starts_with(WORKTREE_VARIABLE))
                .cloned(),
        });
        let (program, args) =
            script_on_host(workspace, "attach-claude", ATTACH_SH, script_args, cx).await?;
        if env.is_empty() {
            return Ok((program, args));
        }
        let mut command = env;
        command.push(program);
        command.extend(args);
        return Ok(("env".into(), command));
    }
    // SSH refuses a command line as long as the script, so it goes to a file
    // on the host through stdin. PowerShell reads a script file without a
    // byte order mark in the system's code page, which garbles its messages.
    let payload = base64::engine::general_purpose::STANDARD.encode(ATTACH_POWERSHELL);
    let script = format!(
        "{UTF8_OUTPUT}$path = Join-Path $env:TEMP 'zed-claude-attach.ps1'; $temp = \"$path.$PID\"; \
         [IO.File]::WriteAllText($temp, [Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('{payload}')), (New-Object Text.UTF8Encoding $true)); \
         Move-Item -Force -LiteralPath $temp -Destination $path; \
         [Console]::Out.WriteLine($path)\n"
    );
    let output = run(
        workspace,
        "powershell",
        &["-NoProfile", "-NonInteractive", "-Command", "-"],
        Some(&script),
        cx,
    )
    .await?;
    let output = String::from_utf8_lossy(&output);
    let path = output
        .lines()
        .map(str::trim)
        .rfind(|line| !line.is_empty())
        .context("the host didn't say where it saved the attach script")?;
    let mut args = ["-NoProfile", "-ExecutionPolicy", "Bypass", "-File", path]
        .map(String::from)
        .to_vec();
    args.extend(script_args.iter().cloned());
    if let Some(worktree) = worktree {
        // As base64, which needs no quoting on PowerShell's command line.
        args.push("-folder".into());
        args.push(
            base64::engine::general_purpose::STANDARD
                .encode(worktree.to_string_lossy().as_bytes()),
        );
    }
    Ok(("powershell".into(), args))
}

/// Ends the session `session_id` on the host of `workspace`: a background
/// session through Claude Code under its `job_id`, which keeps the stopped
/// job (see [`crate::stop_local_background_session`]), another one by its
/// `pid`.
/// Waits until `claude agents` no longer lists the session, and tells whether
/// it stopped anything.
///
/// The host is read first, since the row can be older than what runs there:
/// a session the host doesn't run any more, or whose job moved on to another
/// conversation with `/clear`, counts as stopped already. With
/// `only_if_idle`, a session that works or runs a command keeps running, and
/// so does a background one that a terminal shows besides the given number
/// of ours, counted on the host in the same command that stops it, as
/// another Mac can attach while the host is read.
pub(crate) async fn stop_session(
    workspace: &WeakEntity<Workspace>,
    pid: u32,
    session_id: &str,
    job_id: &str,
    background: bool,
    only_if_idle: Option<usize>,
    cx: &mut AsyncApp,
) -> Result<bool> {
    let host = workspace.read_with(cx, |workspace, cx| {
        workspace
            .project()
            .read(cx)
            .remote_connection_options(cx)
            .map(|options| options.display_name())
            .context("the project is not on a remote host")
    })??;
    let is_windows = host_is_windows(workspace, cx)?;
    let store = cx.update(|cx| ClaudeSessionStore::global(cx));
    // What the host runs now replaces what the sidebar shows at once.
    let read_host = async |cx: &mut AsyncApp| -> Result<Option<LiveSession>> {
        let read_at = cx.background_executor().now();
        let live = running_sessions(workspace, &host, cx).await?;
        let session = live.get(session_id).cloned();
        store.update(cx, |store, cx| store.set_host_running(&host, live, read_at, cx));
        Ok(session.filter(|session| {
            if background {
                session.job_id == job_id
            } else {
                session.pid == pid
            }
        }))
    };
    let Some(session) = read_host(cx).await? else {
        return Ok(false);
    };
    if only_if_idle.is_some() && (session.status != LiveStatus::Idle || session.running_command) {
        return Ok(false);
    }
    let pid = pid.to_string();
    // Each try gives up at `deadline`, also when the connection is gone
    // or the host doesn't answer.
    let run_until = async |program: &str, args: &[&str], deadline: Instant, cx: &mut AsyncApp| {
        let left = deadline.saturating_duration_since(cx.background_executor().now());
        let timeout = cx.background_executor().timer(left);
        futures::select_biased! {
            output = run(workspace, program, args, None, cx).fuse() => output,
            _ = timeout.fuse() => Err(anyhow!("no answer from {host} in time")),
        }
    };
    if session.plain {
        // A tab of it can have started opening while the host was read.
        if only_if_idle.is_some() && cx.update(|cx| crate::shown_in_any_window(session_id, cx)) {
            return Ok(false);
        }
        let (install, tabs) = match only_if_idle {
            Some(_) => (
                crate::terminal_driver::zed_identity().0,
                cx.update(|cx| crate::keeper_tabs_of(session_id, cx)).join(","),
            ),
            None => Default::default(),
        };
        // A keeper that doesn't answer, as one that hangs, must not leave
        // the row at "Stopping…" for good (a test on 2026-11-26: without a
        // limit the stop never ended, and the row never opened again).
        let stop_until = cx.background_executor().now() + Duration::from_secs(30);
        // The keeper's name as the host says it now. The row can be older:
        // while Claude starts itself again as a child of the launcher's
        // program (after its first Code Mode dialog), the keeper's state
        // file names that program for up to a second, and a row read then
        // is no kept session's and has no keeper's name. A Stop on such a
        // row found no state file ("gone"), closed the tab and left Claude
        // running (2 of 6 stops in a test on 2026-11-26).
        let output = run_until(
            "sh",
            &["-c", STOP_KEPT_CLAUDE, "sh", &session.job_id, session_id, &install, &tabs],
            stop_until,
            cx,
        )
        .await?;
        // Anything but "stopped": it works, a tab of another Zed shows it,
        // its keeper shows another conversation by now, or it is gone.
        let answer = last_line(&output);
        if answer != "stopped" {
            // The keeper's Claude went on to another conversation with
            // `/clear` after the host was read above: the list still has the
            // conversation before, and the tab that closed at the click
            // finds none to open again for. What the host runs now tells
            // (a test on 2026-11-26: a Stop 0.3 s after `/clear` left the
            // new conversation running without a tab).
            if answer == "moved" {
                read_host(cx).await?;
            }
            return Ok(false);
        }
    } else if background {
        let claude_until = async |args: &[&str], deadline: Instant, cx: &mut AsyncApp| {
            run_until("claude", args, deadline, cx).await
        };
        // `claude` itself can take seconds to start on a host that just
        // booted, and a stop that answers late still happened.
        let stop_until = cx.background_executor().now() + Duration::from_secs(30);
        // A tab of it can have started opening while the host was read; its
        // `claude attach` doesn't run yet for the host to count.
        if only_if_idle.is_some() && cx.update(|cx| crate::shown_in_any_window(session_id, cx)) {
            return Ok(false);
        }
        match only_if_idle {
            // A Windows host lets one terminal attach at a time.
            Some(ours) if !is_windows => {
                let ours = ours.to_string();
                let script = format!("{COUNT_ATTACHED}{STOP_UNLESS_SHOWN}{STOP_MARKED}");
                let output = run_until(
                    "sh",
                    &["-c", &script, "sh", job_id, &ours],
                    stop_until,
                    cx,
                )
                .await?;
                if last_line(&output) == "shown" {
                    return Ok(false);
                }
            }
            _ if !is_windows => {
                run_until("sh", &["-c", STOP_MARKED, "sh", job_id], stop_until, cx).await?;
            }
            _ => {
                claude_until(&["stop", job_id], stop_until, cx).await?;
            }
        }
        // Claude Code keeps the stopped job with the session's model and
        // permission mode, which `claude attach <job>` in the attach scripts
        // starts it again with; `claude agents` no longer lists it, which
        // the check below waits for.
    } else if is_windows {
        // Console programs don't react to a plain `taskkill`, so it is forced.
        // The conversation is on disk already, so nothing is lost.
        run(workspace, "taskkill", &["/PID", &pid, "/T", "/F"], None, cx).await?;
    } else {
        run(workspace, "kill", &[&pid], None, cx).await?;
    }
    for _ in 0..4 {
        if read_host(cx).await?.is_none() {
            return Ok(true);
        }
        cx.background_executor()
            .timer(Duration::from_millis(500))
            .await;
    }
    anyhow::ensure!(
        !is_windows && !background,
        "Claude is still running on {host}"
    );
    run(workspace, "kill", &["-9", &pid], None, cx).await?;
    Ok(true)
}

/// Stops the plain Claude that the `zed-term` named `$1` keeps, while it
/// still shows session `$2`: the keeper checks that as it stops, as the
/// tab's Claude can have moved on to another conversation with `/clear`
/// since the list was read. With `$3`, this Zed's installation, only an idle
/// one, and only while every tab connected to it is one of `$4`, the tabs
/// this Zed linked to the session, as the one that just closed (without
/// `$4`, as for a tab from before a restart of Zed: while no tab of another
/// Zed is connected). The keeper decides that together with the tabs that
/// connect to it, so none can come between the check and the stop, also
/// not one another window of this Zed opened after the sidebar looked.
/// Prints what `zed-term stop` does: "stopped", "busy", "shown", "moved",
/// "gone" or "unreachable". The keeper's program is the one its state file
/// names, which speaks its version.
pub(crate) const STOP_KEPT_CLAUDE: &str = r#"state=$HOME/.cache/zed-term/claude/$1
program=$(sed -n 's/^program=//p' "$state" 2>/dev/null)
[ -x "$program" ] || { echo gone; exit 0; }
if [ -n "$4" ]; then
  exec "$program" stop "$1" --session "$2" --idle --tabs "$4"
elif [ -n "$3" ]; then
  exec "$program" stop "$1" --session "$2" --idle --only-for "$3"
fi
exec "$program" stop "$1" --session "$2"
"#;

/// [`STOP_KEPT_CLAUDE`] on this machine; whether it stopped the session.
pub(crate) async fn stop_kept_claude_here(
    name: &str,
    session_id: &str,
    only_if_idle: Option<Vec<String>>,
) -> Result<bool> {
    let (install, tabs) = match only_if_idle {
        Some(tabs) => (crate::terminal_driver::zed_identity().0, tabs.join(",")),
        None => Default::default(),
    };
    let output = util::command::new_command("sh")
        .args(["-c", STOP_KEPT_CLAUDE, "sh", name, session_id, &install, &tabs])
        .stdin(util::command::Stdio::null())
        .kill_on_drop(true)
        .output()
        .await?;
    anyhow::ensure!(
        output.status.success(),
        "stopping {name} failed: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    // One that is gone needs no stop.
    Ok(matches!(last_line(&output.stdout).as_str(), "stopped" | "gone"))
}

/// Defines `count_attached <job>`, which prints how many terminals show the
/// background job: its `claude attach` processes (also run as
/// `node …/claude-code/cli.js`), where the one `zed-term` keeps counts as
/// the tabs connected to it (its record's seventh line; zed-term's own
/// processes end their arguments with that command too), and the one in the
/// job's tmux server (see `keep` in `attach.sh`) as the clients attached to
/// that server.
pub(crate) const COUNT_ATTACHED: &str = "count_attached() { \
    clients=$(ps -eo args= | grep -v zed-term | grep -c \"claude.* attach $1\\$\") || clients=0; \
    socket=\"$HOME/.cache/zed-claude/tmux/$1\"; \
    kept=\"$HOME/.cache/zed-term/kept/claude-$1\"; \
    if [ -f \"$kept\" ]; then \
    clients=$((clients - 1 + $(sed -n 7p \"$kept\"))); fi; \
    if [ -S \"$socket\" ] && tmux -S \"$socket\" has-session 2>/dev/null; then \
    clients=$((clients - 1 + $(tmux -S \"$socket\" list-clients 2>/dev/null | wc -l))); fi; \
    echo \"$clients\"; }; ";

/// Goes on to [`STOP_MARKED`] unless more than `$2` terminals attach to the
/// background job `$1` (see [`COUNT_ATTACHED`]), and then prints "shown".
const STOP_UNLESS_SHOWN: &str = "clients=$(count_attached \"$1\") || clients=0; \
    if [ \"$clients\" -gt \"$2\" ]; then echo shown; exit 0; fi; ";

/// Stops the background job `$1`, and first leaves a file that says the
/// sidebar stopped it, `~/.cache/zed-claude/stopped/<job>`, for the attach
/// script of a tab on any Mac: Claude Code calls a job "stopped" only when
/// `claude stop` ended a turn, and leaves one whose turn was done as "done",
/// as one it let go by itself, so the tab of another Mac whose connection
/// came back started a session you stopped (2026-11-16, twice the same
/// session). A click on the session's row removes the file (`attach.sh`).
pub(crate) const STOP_MARKED: &str = "mkdir -p \"$HOME/.cache/zed-claude/stopped\" && \
    : > \"$HOME/.cache/zed-claude/stopped/$1\"; exec claude stop \"$1\"";

/// How many terminals on the host of `workspace` show the background job
/// `job_id` besides `ours`, as `claude attach` does in another Zed or a
/// terminal there. With `wait_for_ours` it counts again for some seconds
/// while there are more, as the `claude attach` of a tab that just closed
/// takes a moment to end, on a busy host several seconds; a tab that is
/// still open has nothing to wait for. A Windows host lets one terminal
/// attach at a time, and drops the others.
pub(crate) async fn other_attach_clients(
    workspace: &WeakEntity<Workspace>,
    job_id: &str,
    ours: usize,
    wait_for_ours: bool,
    cx: &mut AsyncApp,
) -> Result<usize> {
    if host_is_windows(workspace, cx)? {
        return Ok(0);
    }
    let script = count_attached_script();
    let ours_arg = ours.to_string();
    let tries = if wait_for_ours { "8" } else { "1" };
    let output = run(
        workspace,
        "sh",
        &["-c", &script, "sh", job_id, &ours_arg, tries],
        None,
        cx,
    )
    .await?;
    let clients: usize = last_line(&output)
        .parse()
        .context("the host didn't count the terminals of the session")?;
    Ok(clients.saturating_sub(ours))
}

/// `sh -c` with `job ours tries`: prints how many terminals show the
/// background job (see [`COUNT_ATTACHED`]), counting up to `tries` times, a
/// second apart, while more than `ours` do.
pub(crate) fn count_attached_script() -> String {
    format!(
        "{COUNT_ATTACHED}try=0; while :; do clients=$(count_attached \"$1\") || exit 1; \
        try=$((try + 1)); [ \"$clients\" -le \"$2\" ] || [ \"$try\" -ge \"$3\" ] && break; \
        sleep 1; done; echo \"$clients\""
    )
}

/// What a script printed last: the shell's startup files can print first.
fn last_line(output: &[u8]) -> String {
    String::from_utf8_lossy(output)
        .lines()
        .map(str::trim)
        .rfind(|line| !line.is_empty())
        .unwrap_or_default()
        .to_string()
}

/// The connection works: also after a missed heartbeat, which Zed answers
/// by connecting again only when more follow.
pub(crate) fn is_up(state: remote::ConnectionState) -> bool {
    matches!(
        state,
        remote::ConnectionState::Connected | remote::ConnectionState::HeartbeatMissed
    )
}

/// Runs `program` on the host of `workspace`'s project through Zed's
/// connection, and returns what it printed. A script goes in on `stdin`,
/// since it needs no quoting there.
pub(crate) async fn run(
    workspace: &WeakEntity<Workspace>,
    program: &str,
    args: &[&str],
    stdin: Option<&str>,
    cx: &mut AsyncApp,
) -> Result<Vec<u8>> {
    run_with_timeout(workspace, program, args, stdin, COMMAND_TIMEOUT, cx).await
}

/// [`run`] for a command that may take longer than [`COMMAND_TIMEOUT`],
/// such as a request to Claude.
pub(crate) async fn run_with_timeout(
    workspace: &WeakEntity<Workspace>,
    program: &str,
    args: &[&str],
    stdin: Option<&str>,
    command_timeout: Duration,
    cx: &mut AsyncApp,
) -> Result<Vec<u8>> {
    run_with_input(
        workspace,
        program,
        args,
        stdin.map(str::as_bytes),
        command_timeout,
        cx,
    )
    .await
}

/// [`run_with_timeout`] with bytes for its stdin, such as a program.
pub(crate) async fn run_with_input(
    workspace: &WeakEntity<Workspace>,
    program: &str,
    args: &[&str],
    stdin: Option<&[u8]>,
    command_timeout: Duration,
    cx: &mut AsyncApp,
) -> Result<Vec<u8>> {
    // Reading the environment runs the login shell on the host, which can
    // hang as well.
    let mut timeout = cx.background_executor().timer(COMMAND_TIMEOUT).fuse();
    // An SSH command gets no login environment, so `claude` installed under
    // the home folder isn't on its PATH. Terminals get the environment Zed
    // read from the project's folder on the host, and so does this.
    let environment = workspace.update(cx, |workspace, cx| {
        let project = workspace.project().clone();
        let root = project
            .read(cx)
            .visible_worktrees(cx)
            .next()
            .map(|worktree| worktree.read(cx).abs_path())?;
        let environment = project.read(cx).environment().clone();
        Some(environment.update(cx, |environment, cx| {
            environment.directory_environment(root, cx)
        }))
    })?;
    let environment = match environment {
        Some(environment) => {
            let environment = environment.fuse();
            futures::pin_mut!(environment);
            futures::select_biased! {
                environment = environment => environment.unwrap_or_default(),
                _ = timeout => anyhow::bail!(
                    "the login shell on the host took longer than {} s to start",
                    COMMAND_TIMEOUT.as_secs()
                ),
            }
        }
        None => HashMap::default(),
    };
    run_command(workspace, program, args, stdin, &environment, command_timeout, cx).await
}

/// Runs `program` with `args` on the host of `workspace` with
/// `environment`, which goes in a file on the host (see
/// `remote::host_files`).
async fn run_command(
    workspace: &WeakEntity<Workspace>,
    program: &str,
    args: &[&str],
    stdin: Option<&[u8]>,
    environment: &HashMap<String, String>,
    command_timeout: Duration,
    cx: &mut AsyncApp,
) -> Result<Vec<u8>> {
    let command = workspace.read_with(cx, |workspace, cx| {
        let client = workspace
            .project()
            .read(cx)
            .remote_client()
            .context("the project is not on a remote host")?;
        let args: Vec<String> = args.iter().map(|arg| arg.to_string()).collect();
        anyhow::Ok(client.read(cx).build_command_through_files(
            Some(program.to_string()),
            &args,
            environment,
            None,
            None,
            Interactive::No,
            cx,
        ))
    })??;
    let command = command.await?;
    let mut child = util::command::new_command(&command.program)
        .args(&command.args)
        .envs(&command.env)
        .stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let output = async {
        if let Some(input) = stdin
            && let Some(mut child_stdin) = child.stdin.take()
        {
            child_stdin.write_all(input).await?;
            // The end of stdin tells the shell the script is complete.
            drop(child_stdin);
        }
        anyhow::Ok(child.output().await?)
    }
    .fuse();
    let mut timeout = cx.background_executor().timer(command_timeout).fuse();
    futures::pin_mut!(output);
    let output = futures::select_biased! {
        output = output => output?,
        _ = timeout => anyhow::bail!("`{program}` took longer than {} s on the host", command_timeout.as_secs()),
    };
    anyhow::ensure!(
        output.status.success(),
        "`{program} {}` failed: {}",
        args.join(" "),
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(output.stdout)
}

/// [`run`] for the project of `workspace` on this machine: runs `program`
/// here, with the environment Zed read from your login shell in `folder`,
/// which a terminal of the project there gets too, as the PATH that finds
/// `claude`.
async fn run_here(
    workspace: &WeakEntity<Workspace>,
    folder: &Path,
    program: &str,
    args: &[&str],
    cx: &mut AsyncApp,
) -> Result<Vec<u8>> {
    let environment = workspace.update(cx, |workspace, cx| {
        let environment = workspace.project().read(cx).environment().clone();
        // As Zed asks for a terminal's, so the two share one read.
        let shell = task::Shell::Program(util::get_system_shell());
        environment.update(cx, |environment, cx| {
            environment.local_directory_environment(&shell, folder.into(), cx)
        })
    })?;
    let mut timeout = cx.background_executor().timer(COMMAND_TIMEOUT).fuse();
    let environment = environment.fuse();
    futures::pin_mut!(environment);
    let environment = futures::select_biased! {
        environment = environment => environment.unwrap_or_default(),
        _ = timeout => anyhow::bail!(
            "your login shell took longer than {} s to start",
            COMMAND_TIMEOUT.as_secs()
        ),
    };
    let mut command = util::command::new_command(program);
    command
        .args(args)
        .envs(&environment)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let output = command.output().fuse();
    let mut timeout = cx.background_executor().timer(COMMAND_TIMEOUT).fuse();
    futures::pin_mut!(output);
    let output = futures::select_biased! {
        output = output => output?,
        _ = timeout => anyhow::bail!("`{program}` took longer than {} s", COMMAND_TIMEOUT.as_secs()),
    };
    anyhow::ensure!(
        output.status.success(),
        "`{program}` failed: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(output.stdout)
}

/// Claude's ACP adapter on the host, through the connection the project's
/// agent panel shares. With `closed`, that connection is replaced by a new
/// adapter, unless the panel has replaced it already.
async fn adapter_session_list(
    workspace: &WeakEntity<Workspace>,
    closed: Option<&Entity<AgentConnectionEntry>>,
    cx: &mut AsyncApp,
) -> Result<(Entity<AgentConnectionEntry>, Rc<dyn AgentSessionList>)> {
    let entry = workspace.update(cx, |workspace, cx| {
        let panel = workspace
            .panel::<AgentPanel>(cx)
            .context(PANEL_NOT_LOADED)?;
        let connections = panel.read(cx).connection_store().clone();
        let agent = Agent::from(AgentId::new(CLAUDE_AGENT_ID));
        let server: Rc<dyn AgentServer> = Rc::new(CustomAgentServer::new(agent.id()));
        anyhow::Ok(connections.update(cx, |connections, cx| {
            if closed.is_some() && connections.entry(&agent) == closed {
                connections.restart_connection(agent, server, cx)
            } else {
                connections.request_connection(agent, server, cx)
            }
        }))
    })??;
    let connecting = entry.read_with(cx, |entry, _| entry.wait_for_connection());
    let connected = connecting
        .await
        .map_err(|error| anyhow!("Claude's ACP adapter didn't start: {error}"))?;
    let list = cx
        .update(|cx| connected.connection.session_list(cx))
        .context("Claude's ACP adapter can't list sessions")?;
    Ok((entry, list))
}

/// The adapter has exited, such as with the SSH connection it ran over.
fn is_closed_connection(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<agent_client_protocol::Error>()
        .is_some_and(agent_client_protocol::is_incoming_transport_closed)
}

/// The error of a request to the adapter, as it shows on the folder, without
/// the details a closed connection carries.
fn adapter_error(error: anyhow::Error) -> anyhow::Error {
    if is_closed_connection(&error) {
        anyhow!("Claude's ACP adapter has exited")
    } else {
        error
    }
}

/// [`list_sessions`], or an error once the adapter has taken too long.
async fn list_sessions_in_time(
    workspace: &WeakEntity<Workspace>,
    folder: &RemoteFolder,
    cx: &mut AsyncApp,
) -> Result<Vec<ClaudeSession>> {
    let mut timeout = cx.background_executor().timer(HISTORY_TIMEOUT).fuse();
    let listing = list_sessions(workspace, folder, cx).fuse();
    futures::pin_mut!(listing);
    futures::select_biased! {
        listed = listing => listed,
        _ = timeout => Err(anyhow!("Claude's ACP adapter didn't list the sessions in time")),
    }
}

/// The lists of the earlier sessions of every host's folders, for the
/// projects of every window, see [`list_in_turn`].
#[derive(Default)]
struct FolderLists {
    /// Held while a folder of the host is listed. This lock goes to a list
    /// that has waited ahead of one that asks later, so the reader's lists
    /// of the folders no window has open, which follow each other without
    /// a pause, keep an open folder waiting for one of them at most.
    turns: HashMap<String, Rc<smol::lock::Mutex<()>>>,
    /// When the last list of each folder started, and what it found.
    listed: HashMap<RemoteFolderKey, (Instant, Vec<ClaudeSession>)>,
}

#[derive(Default)]
struct GlobalFolderLists(Rc<RefCell<FolderLists>>);

impl Global for GlobalFolderLists {}

/// Runs `list`, which lists the earlier sessions of `folder`, once no other
/// list of a folder on its host runs, and returns what it found. When a
/// list of the same folder started at `after` or later meanwhile, as for the same
/// project in another window, that one's sessions are returned and `list`
/// doesn't run.
///
/// Before 2026-11-19 every project listed its own folder as soon as the
/// list was due, through an adapter of its own on the host. Each adapter is
/// a session on the one SSH connection Zed has to the host, besides the one
/// of each project's server and of each tab, and sshd refuses the sessions
/// past its `MaxSessions` (64 on the devbox, 10 where nobody changed it),
/// after which `ssh` makes a connection of its own for every command: a
/// test window with 15 projects and 7 tabs on a host held 37 sessions, two
/// such windows 67, and those then made 98 SSH connections a minute while
/// idle. All projects' lists also came at once when the connection came
/// back, each starting its adapter again: of the 17 times the MacBook
/// connected its 9 projects again while someone used it, in the day up to
/// 2026-11-18, 121 adapters started and 50 lists didn't come in time.
async fn list_in_turn(
    lists: &Rc<RefCell<FolderLists>>,
    folder: RemoteFolderKey,
    after: Instant,
    executor: &BackgroundExecutor,
    list: impl Future<Output = Result<Vec<ClaudeSession>>>,
) -> Result<Vec<ClaudeSession>> {
    let turn = lists
        .borrow_mut()
        .turns
        .entry(folder.0.clone())
        .or_default()
        .clone();
    let _turn = turn.lock().await;
    if let Some((started, sessions)) = lists.borrow().listed.get(&folder)
        && *started >= after
    {
        return Ok(sessions.clone());
    }
    let started = executor.now();
    let sessions = list.await?;
    lists
        .borrow_mut()
        .listed
        .insert(folder, (started, sessions.clone()));
    Ok(sessions)
}

/// Lists the earlier sessions of `folder` in its host's turn
/// ([`list_in_turn`]), through the project that reads the host, in whatever
/// window it is: Claude's adapter lists any folder it is asked for, so the
/// reader's lists them all, as it did the folders no window has open, and
/// the other projects start none.
async fn list_folder(
    folder: &RemoteFolder,
    after: Instant,
    store: &Entity<ClaudeSessionStore>,
    shared: &Entity<crate::SharedState>,
    cx: &mut AsyncApp,
) -> Result<Vec<ClaudeSession>> {
    let lists = cx.update(|cx| cx.default_global::<GlobalFolderLists>().0.clone());
    let executor = cx.background_executor().clone();
    list_in_turn(&lists, folder.key(), after, &executor, async {
        let reader = cx
            .update(|cx| reader_workspace(&folder.host, store, shared, cx))
            .with_context(|| format!("no project reads {}", folder.host))?;
        list_sessions_in_time(&reader, folder, cx).await
    })
    .await
}

/// The project that reads `host` ([`ClaudeSessionStore::host_reader`]), in
/// any window.
fn reader_workspace(
    host: &str,
    store: &Entity<ClaudeSessionStore>,
    shared: &Entity<crate::SharedState>,
    cx: &App,
) -> Option<WeakEntity<Workspace>> {
    let reader = store.read(cx).host_reader(host)?;
    shared
        .read(cx)
        .windows
        .iter()
        .filter_map(WeakEntity::upgrade)
        .find_map(|multi_workspace| {
            multi_workspace
                .read(cx)
                .workspaces()
                .find(|workspace| workspace.entity_id() == reader)
                .map(|workspace| workspace.downgrade())
        })
}

/// Lists the folders on `host` that no window has open, each in its turn
/// like the open ones ([`list_folder`]). A folder whose list fails keeps the
/// old one, and one with no sessions left goes.
async fn refresh_closed_folders(
    host: &str,
    store: &Entity<ClaudeSessionStore>,
    shared: &Entity<crate::SharedState>,
    cx: &mut AsyncApp,
) {
    log::debug!("claude sidebar reads closed folders on {host}");
    let folders: Vec<RemoteFolder> = cx.update(|cx| {
        let cache = &shared.read(cx).remote_cache;
        store
            .read(cx)
            .closed_remote_folders(host)
            .into_iter()
            .filter_map(|root| {
                let options = cache.options(host, &root)?;
                Some(RemoteFolder {
                    host: host.to_string(),
                    root,
                    options,
                })
            })
            .collect()
    });
    for folder in folders {
        let now = cx.background_executor().now();
        match list_folder(&folder, now, store, shared, cx).await {
            Ok(sessions) => {
                shared.update(cx, |shared, _| {
                    let changed = if sessions.is_empty() {
                        shared.remote_cache.forget(&folder.host, &folder.root)
                    } else {
                        shared.remote_cache.remember(&folder, &sessions)
                    };
                    if changed {
                        shared.remote_cache.save().log_err();
                    }
                });
                store.update(cx, |store, cx| {
                    store.set_cached_folder_sessions(folder.key(), sessions, cx)
                });
            }
            Err(error) => log::debug!(
                "Couldn't list the Claude sessions in {} on {host}: {error:#}",
                folder.root.display()
            ),
        }
    }
}

/// Asks Claude's ACP adapter on the host for the folder's sessions, through
/// the connection the project's agent panel shares.
async fn list_sessions(
    workspace: &WeakEntity<Workspace>,
    folder: &RemoteFolder,
    cx: &mut AsyncApp,
) -> Result<Vec<ClaudeSession>> {
    log::debug!("claude sidebar reads history on {}", folder.host);
    let (entry, mut list) = adapter_session_list(workspace, None, cx).await?;
    let mut restarted = false;

    let mut sessions = Vec::new();
    // The adapter lists the sessions of the folder's git worktrees with the
    // folder's own. Those of other worktree folders, and of removed ones,
    // are asked for by their own folder; a removed one's resume from the
    // project's folder.
    let worktrees = worktree_folders(workspace, folder, cx)
        .await
        .log_err()
        .unwrap_or_default();
    for cwd in std::iter::once(folder.root.clone()).chain(worktrees) {
        let mut cursor: Option<String> = None;
        loop {
            let request = AgentSessionListRequest {
                cwd: Some(cwd.clone()),
                cursor: cursor.clone(),
                ..Default::default()
            };
            let response = match cx
                .update(|cx| list.list_sessions(request.clone(), cx))
                .await
            {
                // Zed keeps the connection to an adapter that has exited, and
                // every later request on it fails the same way.
                Err(error) if !restarted && is_closed_connection(&error) => {
                    restarted = true;
                    log::info!("Claude's ACP adapter has exited, starting it again");
                    list = adapter_session_list(workspace, Some(&entry), cx).await?.1;
                    cx.update(|cx| list.list_sessions(request, cx))
                        .await
                        .map_err(adapter_error)?
                }
                response => response.map_err(adapter_error)?,
            };
            for info in response.sessions {
                let session = session_from_info(info, folder);
                // A conversation that only had `/clear` was never used; a
                // running one shows as running.
                if session.title == "/clear" {
                    continue;
                }
                if !sessions
                    .iter()
                    .any(|known: &ClaudeSession| known.id == session.id)
                {
                    sessions.push(session);
                }
            }
            match response.next_cursor {
                Some(next) if Some(&next) != cursor.as_ref() => cursor = Some(next),
                _ => break,
            }
        }
    }
    // The adapter also lists other worktrees' sessions and `claude -p` runs,
    // which the sidebar leaves out, as on this machine. A list that couldn't
    // be sorted would show them, and keep them in the cache, so it fails and
    // the last list stays.
    let ids: Vec<String> = sessions
        .iter()
        .map(|session: &ClaudeSession| session.id.clone())
        .collect();
    let sorted = sessions_to_leave_out(workspace, folder, &ids, cx).await?;
    sessions.retain(|session| !sorted.left_out.contains(&session.id));
    let mut originals = originals_by_first_message(&sorted.first_messages);
    originals.extend(sorted.forked_from);
    // Resuming such a session in its worktree keeps it working there.
    for session in &mut sessions {
        if let Some(original) = originals.remove(&session.id) {
            session.forked = true;
            session.forked_from = Some(original);
        }
        if let Some(cwd) = sorted.in_worktrees.get(&session.id) {
            // The last folder can be one inside the worktree, while the
            // session is kept with the worktree.
            session.cwd = claude_sessions::worktree_root(cwd).unwrap_or_else(|| cwd.clone());
        }
    }
    // The other agents' sessions of the folder, each listed apart: one that
    // can't be listed keeps what it listed last.
    let host = folder.host.clone();
    for agent in claude_sessions::Agent::ALL {
        if !agent.needs_detection()
            || !cx.update(|cx| {
                ClaudeSessionStore::global(cx)
                    .read(cx)
                    .is_installed(Some(&host), agent)
            })
        {
            continue;
        }
        let listed =
            match agent_driver::list_remote_folder(agent, workspace, &host, &folder.root, cx).await
            {
                Ok(listed) => listed,
                Err(error) => {
                    log::warn!(
                        "Couldn't list the {} sessions in {} on {host}: {error:#}",
                        agent.label(),
                        folder.root.display()
                    );
                    agent_driver::listed_before(agent, &host, &folder.root)
                }
            };
        let known: HashSet<String> = sessions.iter().map(|session| session.id.clone()).collect();
        sessions.extend(
            listed
                .into_iter()
                .filter(|session| !known.contains(&session.id)),
        );
    }
    Ok(sessions)
}

/// A fork keeps the ids of the messages it copied, so a session whose first
/// message also starts an older session is a fork of that one, as on this
/// machine (see `claude_sessions`). `first_messages` has each session's first
/// message and when its transcript was made; the adapter's list has no
/// creation times, only when each session was last used.
fn originals_by_first_message(
    first_messages: &HashMap<String, (String, SystemTime)>,
) -> HashMap<String, String> {
    let mut oldest: HashMap<&str, (&str, SystemTime)> = HashMap::default();
    for (id, (first, created)) in first_messages {
        let known = oldest
            .entry(first.as_str())
            .or_insert((id.as_str(), *created));
        if *created < known.1 {
            *known = (id.as_str(), *created);
        }
    }
    first_messages
        .iter()
        .filter_map(|(id, (first, created))| {
            let (original, original_created) = oldest.get(first.as_str())?;
            (original_created < created).then(|| (id.clone(), original.to_string()))
        })
        .collect()
}

/// The worktrees of `folder`, `.claude/worktrees/<name>`, Claude keeps
/// sessions of, by the folder those sessions were last in, also the removed
/// ones.
async fn worktree_folders(
    workspace: &WeakEntity<Workspace>,
    folder: &RemoteFolder,
    cx: &mut AsyncApp,
) -> Result<Vec<PathBuf>> {
    if host_is_windows(workspace, cx)? {
        return Ok(Vec::new());
    }
    let script = worktree_folders_script(&project_dir_name(&folder.root));
    let output = run(workspace, "sh", &[], Some(&script), cx).await?;
    let worktrees = folder.root.join(".claude").join("worktrees");
    Ok(String::from_utf8_lossy(&output)
        .lines()
        .map(PathBuf::from)
        .filter(|path| path.starts_with(&worktrees))
        .map(|path| claude_sessions::worktree_root(&path).unwrap_or(path))
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect())
}

/// The script [`worktree_folders`] runs on a host other than Windows: it
/// prints the last folder of a session kept with each of the project's
/// worktrees. One `awk` reads the ends of all of them, see
/// [`leave_out_script`]: a pipeline for each took 0.25 s for a folder with
/// 119 worktrees (2026-11-18).
fn worktree_folders_script(dir_name: &str) -> String {
    format!(
        r#"export LC_ALL=C
for dir in "$HOME/.claude/projects/{dir_name}"--claude-worktrees-*/; do
  for file in "$dir"*.jsonl; do
    [ -f "$file" ] || continue
    printf '\n{NEXT_TRANSCRIPT}\n'
    tail -c {TAIL_BYTES} "$file"
    break
  done
done | awk -v next_transcript='{NEXT_TRANSCRIPT}' '
function tell() {{ if (path != "") print path; path = "" }}
$0 == next_transcript {{ tell(); next }}
# A session started in the project folder moves into the worktree, so the
# last folder named is the one of the worktree.
{{
  rest = $0
  while (match(rest, /"cwd":"[^"]*"/)) {{
    path = substr(rest, RSTART + 7, RLENGTH - 8)
    rest = substr(rest, RSTART + RLENGTH)
  }}
}}
END {{ tell() }}'
"#
    )
}

/// The line [`worktree_folders_script`] puts before the end of each
/// transcript. Every line of a transcript ends a JSON object, also the one
/// the end starts in, so none of them is this line.
const NEXT_TRANSCRIPT: &str = "-- the next transcript --";

/// The sessions of the folders `roots` on the host of `workspace` with a
/// message you typed that contains `query`, in any case, each with the first
/// such message, or an empty one when it can't be read. Claude's ACP adapter
/// can't search, so this reads the transcripts on the host, with one command
/// for all the folders. A Windows host isn't searched.
pub(crate) async fn search_prompts(
    workspace: &WeakEntity<Workspace>,
    roots: &[PathBuf],
    query: &str,
    cx: &mut AsyncApp,
) -> Result<HashMap<String, String>> {
    let answer = search_messages(workspace, roots, query, 0, cx).await?;
    Ok(answer
        .matches
        .into_iter()
        .filter_map(|(id, found)| Some((id, found.yours?)))
        .collect())
}

pub(crate) use claude_sessions::MessageMatch;

/// What a machine answered a search of its transcripts with.
#[derive(Debug, Default)]
pub(crate) struct SearchAnswer {
    /// The sessions with the text in a message, each with the line that
    /// has it.
    pub matches: HashMap<String, MessageMatch>,
    /// What kept the machine from reading or writing its index of the
    /// transcripts. The matches are whole all the same: the transcripts
    /// were read for them, which is slower.
    pub index_error: Option<String>,
}

/// How many of a transcript's records of Claude's that may hold the text
/// the script hands over for the search window: records with a text
/// block, which hold no tool call, as Claude Code writes each block of a
/// reply as a record of its own. Zed still reads each one, and a record
/// that has the text only elsewhere is no match.
pub(crate) const REPLIES_READ: usize = 3;

/// [`search_prompts`] for the search window: the sessions with `query` in
/// a message of yours or in a text of Claude's, each with the line that
/// has it. Where the host has this Zed's `zed-term`, that program answers
/// from the index it keeps of the host's transcripts (`claude_index`);
/// elsewhere, as on a kind of machine Zed carries no `zed-term` for, the
/// script reads the transcripts, of each up to `replies` of Claude's
/// records that may have the text. The script took about a minute for any
/// text on the user's devbox (8.8 GB of transcripts in the four projects
/// his sidebar lists there, which that machine doesn't keep in its file
/// cache, 2026-11-22).
pub(crate) async fn search_messages(
    workspace: &WeakEntity<Workspace>,
    roots: &[PathBuf],
    query: &str,
    replies: usize,
    cx: &mut AsyncApp,
) -> Result<SearchAnswer> {
    // The search window asks for no longer text; the sidebar's own box
    // takes any, and a pasted one of 100,000 characters kept a host's
    // `zed-term` busy for half a minute (review, 2026-11-22).
    if query.chars().count() > claude_index::LONGEST_QUERY {
        return Ok(SearchAnswer::default());
    }
    #[cfg(test)]
    if let Some((after, matches)) =
        HOST_SEARCH_ANSWER.with_borrow(|answer| answer.as_ref().map(|answer| answer(query)))
    {
        cx.background_executor().timer(after).await;
        return Ok(SearchAnswer {
            matches,
            index_error: None,
        });
    }
    if host_is_windows(workspace, cx)? {
        return Ok(SearchAnswer::default());
    }
    let dir_names: Vec<String> = roots.iter().map(|root| project_dir_name(root)).collect();
    // The time the folders had while each had a command of its own (before
    // 2026-11-19). A host that has just started reads its transcripts from
    // the disk, and a search that ran out of time shows none of the host's
    // matches.
    let folders = u32::try_from(dir_names.len()).unwrap_or(u32::MAX).max(1);
    let timeout = COMMAND_TIMEOUT.saturating_mul(folders);
    if let Some(program) = crate::terminal_driver::keeper_on_host(workspace, cx).await {
        let mut args = vec!["-c", ZED_TERM_SH, "sh", program.as_str(), "search", query];
        args.extend(dir_names.iter().map(String::as_str));
        match run_with_timeout(workspace, "sh", &args, None, timeout, cx).await {
            Ok(output) => {
                let (matches, index_error) = claude_index::read_answer(&output);
                if let Some(error) = &index_error {
                    log::warn!(
                        "claude sidebar: a host's zed-term couldn't write its index of the transcripts, and read them for this search: {error}"
                    );
                }
                return Ok(SearchAnswer {
                    matches: matches
                        .into_iter()
                        .filter(|(id, _)| is_session_id(id))
                        .collect(),
                    index_error,
                });
            }
            Err(error) => {
                log::warn!("claude sidebar's search through zed-term failed, the script searches: {error:#}")
            }
        }
    }
    let script = search_prompts_script();
    let written = as_json_writes(query);
    let pattern = message_pattern(query);
    let replies = replies.to_string();
    let mut args = vec!["-c", script.as_str(), "sh", &written, &pattern, &replies];
    args.extend(dir_names.iter().map(String::as_str));
    let output = run_with_timeout(workspace, "sh", &args, None, timeout, cx).await?;
    Ok(SearchAnswer {
        matches: parse_prompt_matches(&output, query),
        index_error: None,
    })
}

/// Runs this Zed's `zed-term` on a host: its name in
/// `~/.cache/zed-term/bin` is `$1`, and its arguments follow.
const ZED_TERM_SH: &str = r#"program="$HOME/.cache/zed-term/bin/$1"; shift; exec "$program" "$@""#;

/// How long a host has to read its transcripts ahead of a search: 13 GB
/// at the 170 MB a second of the devbox's disk take 80 s, at the lowest
/// priority more.
const READ_AHEAD_TIMEOUT: Duration = Duration::from_secs(30 * 60);

/// Has the host's `zed-term` bring its index of the transcripts of
/// `roots` up to date, at the lowest priority for the processor and the
/// disk, so that the first search doesn't wait for the transcripts to be
/// read. A search that comes meanwhile reads no transcript a second time:
/// the two take the transcripts one by one, each locks the index file of
/// the one it reads, and the other waits there and finds it read.
pub(crate) async fn read_ahead_for_search(
    workspace: &WeakEntity<Workspace>,
    roots: &[PathBuf],
    cx: &mut AsyncApp,
) -> Result<()> {
    if host_is_windows(workspace, cx)? {
        return Ok(());
    }
    let Some(program) = crate::terminal_driver::keeper_on_host(workspace, cx).await else {
        return Ok(());
    };
    let dir_names: Vec<String> = roots.iter().map(|root| project_dir_name(root)).collect();
    let mut args = vec!["-c", ZED_TERM_SH, "sh", program.as_str(), "index", "--idle"];
    args.extend(dir_names.iter().map(String::as_str));
    let output = run_with_timeout(workspace, "sh", &args, None, READ_AHEAD_TIMEOUT, cx).await?;
    log::debug!(
        "claude sidebar read ahead for the search: {}",
        String::from_utf8_lossy(&output).trim()
    );
    Ok(())
}

#[cfg(test)]
thread_local! {
    /// What an SSH host answers a search of its transcripts with in a
    /// test, and how long after it was asked, by the test's clock: a
    /// test's host has no transcripts, and its command ends by the
    /// machine's clock.
    pub(crate) static HOST_SEARCH_ANSWER: RefCell<
        Option<Box<dyn Fn(&str) -> (Duration, HashMap<String, MessageMatch>)>>,
    > = const { RefCell::new(None) };
}

/// Where the index of this machine's transcripts is: next to the
/// sidebar's other files of this machine, as on an SSH host.
fn local_index_folder() -> PathBuf {
    #[cfg(not(test))]
    return claude_index::index_folder(paths::home_dir());
    // The tests leave the home folder alone.
    #[cfg(test)]
    return TEST_INDEX_FOLDER
        .with_borrow(|folder| folder.clone())
        .unwrap_or_else(|| paths::data_dir().join("claude-search-index"));
}

#[cfg(test)]
thread_local! {
    /// Where a test has this machine's index, as at a place that can't
    /// be written.
    pub(crate) static TEST_INDEX_FOLDER: RefCell<Option<PathBuf>> = const { RefCell::new(None) };
}

/// [`search_messages`] on this machine, where Claude's answers are in the
/// transcripts alone: `folders` are the folders that hold the transcripts,
/// with their whole paths. Zed keeps the same index here that `zed-term`
/// keeps on a host (`claude_index`): a transcript at a time on each of the
/// executor's threads, and other work of theirs gets its turn between two
/// transcripts. Without a `query` the index is only brought up to date,
/// on two threads, ahead of a search. Dropping this future, as the next
/// key in the search window does, ends the reading at each thread's next
/// line, with what was read in the index.
///
/// For some hours of 2026-11-22 this machine ran the script of the SSH
/// hosts: on the user's Mac mini a search took 16 to 39 s over 388
/// transcripts of 1883 MB, as macOS's `grep -i` reads about 65 MB a
/// second. For some more hours Zed read every transcript itself for each
/// search (0.06 to 0.19 s there once the files were in the cache, 0.85 s
/// for the first search after a start, 2.3 GB); the index takes that
/// reading away, and one way serves this machine and the hosts.
pub(crate) async fn search_local_messages(
    folders: Vec<PathBuf>,
    query: Option<String>,
    executor: BackgroundExecutor,
) -> Result<SearchAnswer> {
    let readers = match query {
        Some(_) => executor.num_cpus().max(1),
        None => 2,
    };
    let index_folder = local_index_folder();
    let search = executor
        .spawn(async move {
            claude_index::Search::new(&index_folder, &folders, query.as_deref())
        })
        .await;
    let search = Arc::new(search);
    let _ends_with_this = EndsSearch(search.clone());
    let readers: Vec<Task<()>> = (0..readers)
        .map(|_| {
            executor.spawn({
                let search = search.clone();
                async move {
                    while search.search_next() {
                        smol::future::yield_now().await;
                    }
                }
            })
        })
        .collect();
    futures::future::join_all(readers).await;
    let index_error = search.index_error();
    if let Some(error) = &index_error {
        log::warn!(
            "claude sidebar couldn't write its index of this machine's transcripts, and read them for this search: {error}"
        );
    }
    Ok(SearchAnswer {
        matches: search
            .matches()
            .into_iter()
            .filter(|(id, _)| is_session_id(id))
            .collect(),
        index_error,
    })
}

/// Ends a search of this machine's transcripts when it is dropped.
struct EndsSearch(Arc<claude_index::Search>);

impl Drop for EndsSearch {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

/// The text as it stands inside a string of a transcript: a quote and a
/// backslash have a backslash before them. The script's first `grep`
/// looked for a text as typed, and one with a quote, a backslash or a tab
/// in it found no transcript (2026-11-22).
fn as_json_writes(text: &str) -> String {
    let in_json = serde_json::Value::String(text.to_string()).to_string();
    in_json
        .strip_prefix('"')
        .and_then(|text| text.strip_suffix('"'))
        .unwrap_or(text)
        .to_string()
}

/// The pattern the script's `grep -E -i` finds the records by that have
/// `query` in the text of a message: after `"content":"`, `"text":"` or
/// the `"prompt":"` of a message sent while Claude worked, before the
/// string ends. A transcript's line is one JSON object, where a quote
/// inside a string has a backslash before it. The query is written as
/// JSON writes it, with the pattern's own signs taken literally.
fn message_pattern(query: &str) -> String {
    let mut pattern = String::from(r#""(content|text|prompt)":"([^"\\]|\\.)*"#);
    for char in as_json_writes(query).chars() {
        if r"\.[]{}()*+?^$|".contains(char) {
            pattern.push('\\');
        }
        pattern.push(char);
    }
    pattern
}

/// The script [`search_messages`] runs on a host without `zed-term`, with
/// the query as `$1`, written as a transcript writes it
/// ([`as_json_writes`]), the pattern of [`message_pattern`] as `$2`, how
/// many of Claude's records to hand over as `$3`, and after them each folder to search: its name as
/// Claude keeps it in `~/.claude/projects`, or its whole path. It prints a
/// line for each record found: the session's id, `you` or `claude`, and
/// the record, cut to [`MATCH_BYTES`]. One `grep` for each folder finds the
/// transcripts that have the query at all, and only those are read for a
/// message. Before 2026-11-19 each folder had a command of its
/// own, one after the other, and each ran `grep`, `grep`, `head` and
/// `basename` for every transcript: a search over the 15 folders of a test
/// host started 15 commands and about 1370 processes, and its matches
/// showed 0.8 to 0.9 s after the last key (0.5 to 0.6 s now, 0.3 s of it
/// the wait for the typing to stop).
///
/// The script prints an empty line before each folder. A search the next
/// key replaced has its `ssh` ended, which the script, without a terminal,
/// learns only when it writes: a `grep` that finds nothing writes nothing,
/// so for a day (2026-11-19) the script of each search given up went on to
/// read every folder of the host, where a command for each folder had
/// stopped after the one it was in. The write fails once nobody reads,
/// and the script ends there; a write that fails while Zed still reads
/// fails the script, which Zed logs.
///
/// `xargs` hands the transcripts to as many `grep`s as their paths need.
/// With all of a folder's paths on one command line, a folder whose paths
/// were longer than the system allows (2 MB on Linux, 1 MB on macOS)
/// started no `grep` and had no match, with nothing said: 26000
/// transcripts in a test on 2026-11-19, where the devbox's largest folder
/// had 880 and 120 KB of paths. `printf` is a part of the shell, which has
/// no such limit.
///
/// A transcript with the query is read by one `grep` for the records you
/// typed and Claude's, one for those of them that have the query in a
/// message's text, and one `awk` that keeps the first one you typed and
/// the first ones of Claude's with a text block. Until 2026-11-22 the
/// first record you typed that had the query anywhere was taken, also in
/// the folder's path that every record names, and Claude's records were
/// not looked at (the user, 2026-11-22: he searched for a word of an
/// answer several times and found nothing). The pattern only sees the
/// records of messages: over a whole transcript, whose records of
/// attachments and requests are lines of 50 to 75 KB, it took 14 s for a
/// word that every one of 300 transcripts has (163 MB, on a test instance
/// on 2026-11-22), where the script before took 0.58 s and this one
/// 0.34 s. A message you sent while Claude worked, which Claude took into
/// that turn, counts as one you typed: its record is an attachment of the
/// type `queued_command`, in the mode `prompt` and from a human, where
/// what a background task tells comes the same way with other marks
/// (found in review on 2026-11-22: such messages were passed by).
fn search_prompts_script() -> String {
    format!(
        r#"query=$1
pattern=$2
replies=$3
shift 3
for dir in "$@"; do
  echo || exit 1
  case $dir in
    /*) ;;
    *) dir="$HOME/.claude/projects/$dir" ;;
  esac
  printf '%s\0' "$dir"/*.jsonl "$dir"--claude-worktrees-*/*.jsonl |
    xargs -0 grep -l -F -i -- "$query" 2>/dev/null |
    while IFS= read -r file; do
      id=${{file##*/}}
      grep -F -e '"promptSource":"typed"' -e '"promptSource":"queued"' -e '"type":"queued_command"' -e '"type":"assistant"' -- "$file" |
        grep -E -i -- "$pattern" | awk -v id="${{id%.jsonl}}" -v replies="$replies" '
        /"promptSource":"(typed|queued)"/ || (/"type":"queued_command"/ && /"commandMode":"prompt"/ && index($0, "\"origin\":{{\"kind\":\"human\"}}")) {{
          if (!yours) {{ yours = 1; print id "\tyou\t" substr($0, 1, {MATCH_BYTES}) }}
          next
        }}
        claudes < replies && /"type":"assistant"/ && index($0, "\"type\":\"text\",\"text\":\"") {{
          claudes++
          print id "\tclaude\t" substr($0, 1, {MATCH_BYTES})
        }}
        yours && claudes >= replies {{ exit }}'
    done
done
# The loop's last test can fail, which would fail the script.
true
"#
    )
}

/// How much of a matching record comes back. A pasted prompt can be
/// megabytes long, and a cut record still tells that the session matched.
const MATCH_BYTES: u64 = 64 * 1024;

/// What the lines of [`search_prompts_script`] say, for `query` in lower
/// case: a record is read as the sidebar reads a transcript, and counts
/// when the text of its message has the query, with the line that has it,
/// as the index gives it. A record of yours that was cut counts with no
/// text, as it has always done.
fn parse_prompt_matches(output: &[u8], query: &str) -> HashMap<String, MessageMatch> {
    let mut matches: HashMap<String, MessageMatch> = HashMap::default();
    for line in output.split(|byte| *byte == b'\n') {
        let mut parts = line.splitn(3, |byte| *byte == b'\t');
        let (Some(id), Some(kind), Some(record)) = (parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        let Some(id) = std::str::from_utf8(id).ok().filter(|id| is_session_id(id)) else {
            continue;
        };
        let matching_line = |text: String| claude_index::matching_line(&text, query);
        match kind {
            b"you" => {
                let cut = serde_json::from_slice::<serde_json::Value>(record).is_err();
                let prompt = claude_sessions::your_message(record).and_then(matching_line);
                if let Some(prompt) = prompt.or_else(|| cut.then(String::new)) {
                    matches
                        .entry(id.to_string())
                        .or_default()
                        .yours
                        .get_or_insert(prompt);
                }
            }
            b"claude" => {
                if let Some(text) = claude_sessions::reply_text(record).and_then(matching_line) {
                    matches
                        .entry(id.to_string())
                        .or_default()
                        .claudes
                        .get_or_insert(text);
                }
            }
            _ => {}
        }
    }
    matches
}

/// What [`sessions_to_leave_out`] found.
#[derive(Default)]
struct SortedSessions {
    left_out: HashSet<String>,
    /// Sessions Claude moved into one of the folder's worktrees, with the
    /// folder each was last in.
    in_worktrees: HashMap<String, PathBuf>,
    /// Forks, with the session each was forked from.
    forked_from: HashMap<String, String>,
    /// The id of each session's first message, and when its transcript was
    /// made.
    first_messages: HashMap<String, (String, SystemTime)>,
}

/// The sessions among `ids` that belong to another folder, as their
/// transcripts are kept with that folder's, or that `claude -p` started, as
/// the first entrypoint in their transcripts says, unless a Paseo agent
/// record on the host names them (Paseo's sessions say `sdk-cli` too). A
/// session keeps the folder it was started in even after the folder moved,
/// so the folder its transcript is kept with is the one that tells. A
/// session Claude moved
/// into one of its worktrees of this folder, `.claude/worktrees/<name>`, is
/// kept with that worktree and still belongs here.
async fn sessions_to_leave_out(
    workspace: &WeakEntity<Workspace>,
    folder: &RemoteFolder,
    ids: &[String],
    cx: &mut AsyncApp,
) -> Result<SortedSessions> {
    // The ids go into a script, so only ones shaped like Claude's are used.
    let ids: Vec<&str> = ids
        .iter()
        .map(String::as_str)
        .filter(|id| is_session_id(id))
        .collect();
    if ids.is_empty() {
        return Ok(SortedSessions::default());
    }
    // Where it isn't there, Claude named the folder some other way, and only
    // the entrypoints are checked.
    let dir_name = project_dir_name(&folder.root);
    let output = if host_is_windows(workspace, cx)? {
        let script = leave_out_powershell(&dir_name, &ids);
        run(
            workspace,
            "powershell",
            &["-NoProfile", "-NonInteractive", "-Command", "-"],
            Some(&script),
            cx,
        )
        .await?
    } else {
        let script = leave_out_script(&dir_name, &ids);
        run(workspace, "sh", &[], Some(&script), cx).await?
    };
    Ok(parse_sorted_sessions(&String::from_utf8_lossy(&output)))
}

/// The script [`sessions_to_leave_out`] runs on a Windows host, for the
/// sessions `ids` of the project whose transcripts Claude keeps in
/// `~/.claude/projects/<dir_name>`.
fn leave_out_powershell(dir_name: &str, ids: &[&str]) -> String {
    let ids = ids
        .iter()
        .map(|id| format!("'{id}'"))
        .collect::<Vec<_>>()
        .join(",");
    // One line, as PowerShell reading commands from stdin runs a block
    // only once it ends.
    format!(
        "{UTF8_OUTPUT}$ProgressPreference = 'SilentlyContinue'; \
         $dir = Join-Path $HOME '.claude\\projects\\{dir_name}'; \
         if (-not (Test-Path $dir)) {{ $dir = $null }}; \
         $paseo = ''; $agents = Join-Path $HOME '.paseo\\agents'; \
         if (Test-Path $agents) {{ $paseo = (Get-ChildItem -Path $agents -Filter '*.json' -Recurse -File | ForEach-Object {{ [System.IO.File]::ReadAllText($_.FullName) }}) -join ' ' }}; \
         foreach ($id in @({ids})) {{ \
         if ($dir) {{ \
         $path = Join-Path $dir ($id + '.jsonl'); \
         if (-not (Test-Path $path)) {{ \
         $kept = Get-ChildItem -Path (Join-Path $HOME ('.claude\\projects\\{dir_name}--claude-worktrees-*\\' + $id + '.jsonl')) -File -ErrorAction SilentlyContinue | Select-Object -First 1; \
         if (-not $kept) {{ [Console]::Out.WriteLine($id); continue }}; \
         $path = $kept.FullName; \
         $tail = [System.IO.File]::Open($path, 'Open', 'Read', 'ReadWrite'); \
         $start = [Math]::Max(0, $tail.Length - {TAIL_BYTES}); \
         [void]$tail.Seek($start, 'Begin'); \
         $bytes = New-Object byte[] ($tail.Length - $start); \
         $count = $tail.Read($bytes, 0, $bytes.Length); \
         $tail.Close(); \
         $cwd = [regex]::Matches([System.Text.Encoding]::UTF8.GetString($bytes, 0, $count), '\"cwd\":\"(?:[^\"\\\\]|\\\\.)*\"'); \
         if ($cwd.Count -gt 0 -and (Test-Path -LiteralPath (('{{' + $cwd[$cwd.Count - 1].Value + '}}') | ConvertFrom-Json).cwd)) {{ [Console]::Out.WriteLine('worktree' + [char]9 + $id + [char]9 + $cwd[$cwd.Count - 1].Value) }} \
         }} \
         }} else {{ \
         $file = Get-ChildItem -Path (Join-Path $HOME ('.claude\\projects\\*\\' + $id + '.jsonl')) -File -ErrorAction SilentlyContinue | Select-Object -First 1; \
         if (-not $file) {{ continue }}; \
         $path = $file.FullName \
         }}; \
         $stream = [System.IO.File]::Open($path, 'Open', 'Read', 'ReadWrite'); \
         $buffer = New-Object byte[] ([Math]::Min($stream.Length, {HEAD_BYTES})); \
         $read = $stream.Read($buffer, 0, $buffer.Length); \
         $stream.Close(); \
         $head = [System.Text.Encoding]::UTF8.GetString($buffer, 0, $read); \
         $found = [regex]::Match($head, '\"entrypoint\":\"([^\"]*)\"'); \
         if ($found.Success -and $found.Groups[1].Value -ne 'cli' -and -not $paseo.Contains($id)) {{ [Console]::Out.WriteLine($id) }}; \
         $fork = [regex]::Match($head, '\"forkedFrom\":\\{{\"sessionId\":\"([^\"]*)\"'); \
         if ($fork.Success) {{ [Console]::Out.WriteLine('fork' + [char]9 + $id + [char]9 + $fork.Groups[1].Value) }}; \
         $user = [regex]::Match($head, '(?m)^.*\"type\":\"user\".*$'); \
         $first = [regex]::Match($user.Value, '\"uuid\":\"([^\"]*)\"'); \
         $made = [DateTimeOffset]::new((Get-Item -LiteralPath $path).CreationTimeUtc).ToUnixTimeSeconds(); \
         if ($first.Success) {{ [Console]::Out.WriteLine('first' + [char]9 + $id + [char]9 + $first.Groups[1].Value + [char]9 + $made) }} }}\n"
    )
}

/// The script [`sessions_to_leave_out`] runs on a host other than Windows,
/// for the sessions `ids` of the project whose transcripts Claude keeps in
/// `~/.claude/projects/<dir_name>`. One `awk` reads the start of every
/// transcript, and only a session kept with one of the folder's worktrees
/// gets programs of its own, for its last folder: the script runs for every
/// folder each `HISTORY_INTERVAL`, and with `head`, `grep`, `sed` and `stat`
/// for each session a folder with 884 of them took 6.9 s and 25784
/// processes on the devbox each minute (2026-11-18; 0.2 s and 78 now).
fn leave_out_script(dir_name: &str, ids: &[&str]) -> String {
    format!(
        r#"export LC_ALL=C
cd "$HOME/.claude/projects" 2>/dev/null || exit 0
dir="./{dir_name}"
if [ -d "$dir" ]; then
  set -- "$dir"/*.jsonl "$dir"--claude-worktrees-*/*.jsonl
else
  dir=
  set -- ./*/*.jsonl
fi
sorted=$( {{
  printf 'file %s\n' "$@"
  # Birth time in seconds on Linux, then macOS.
  if stat -c %W . >/dev/null 2>&1; then
    printf '%s\n' "$@" | xargs stat -c 'made %W %n' 2>/dev/null
  else
    printf '%s\n' "$@" | xargs stat -f 'made %B %N' 2>/dev/null
  fi
  for record in "$HOME"/.paseo/agents/*/*.json; do printf 'paseo %s\n' "$record"; done
  printf 'id %s\n' {ids}
}} | awk -v dir="$dir" -v head={HEAD_BYTES} '{SORT_TRANSCRIPTS_AWK}') || exit 1
printf '%s\n' "$sorted" | {{
  while IFS= read -r line && [ -n "$line" ]; do
    id=${{line%% *}}
    cwd=$(tail -c {TAIL_BYTES} "${{line#* }}" | grep -o '"cwd":"[^"]*"' | tail -n 1)
    # A removed worktree's session resumes from the project's folder.
    path=${{cwd#\"cwd\":\"}}
    path=${{path%\"}}
    [ -n "$cwd" ] && [ -d "$path" ] && printf 'worktree\t%s\t%s\n' "$id" "$cwd"
  done
  cat
}}
"#,
        ids = ids.join(" ")
    )
}

/// The `awk` program of [`leave_out_script`]. It gets the transcripts of
/// the folder and its worktrees (`file <path>`, the folder's own first),
/// when each was made (`made <seconds> <path>`), the host's Paseo agent
/// records (`paseo <path>`) and the sessions asked about (`id <id>`). It
/// prints `<id> <path>` for each session kept with a worktree, whose last
/// folder the shell reads, then an empty line, then the lines
/// [`parse_sorted_sessions`] reads. It reads whole lines until it has `head`
/// bytes of a transcript, so the id of a first message longer than that,
/// as one with a pasted image, is found too. The shell passes it between
/// single quotes, so it has none.
const SORT_TRANSCRIPTS_AWK: &str = r#"
function value(line, key,    at, rest, end) {
  at = index(line, key)
  if (!at) return ""
  rest = substr(line, at + length(key))
  end = index(rest, "\"")
  return end ? substr(rest, 1, end - 1) : ""
}
# Paseo runs Claude through the Agent SDK, so its sessions say `sdk-cli`
# like those of `claude -p`; its agent records name the ones it keeps.
function paseo_names(id,    record, line, count, part, parts) {
  if (!paseo_read) {
    paseo_read = 1
    for (record = 1; record <= record_count; record++) {
      while ((getline line < records[record]) > 0) {
        count = split(line, parts, "\"")
        for (part = 1; part <= count; part++) if (parts[part] in asked) named[parts[part]] = 1
      }
      close(records[record])
    }
  }
  return id in named
}
/^file / {
  path = substr($0, 6); id = path
  sub(/.*\//, "", id); sub(/\.jsonl$/, "", id)
  if (!(id in file)) file[id] = path
  next
}
/^made / {
  rest = substr($0, 6); at = index(rest, " ")
  made[substr(rest, at + 1)] = substr(rest, 1, at - 1)
  next
}
/^paseo / { records[++record_count] = substr($0, 7); next }
/^id / { id = substr($0, 4); ids[++id_count] = id; asked[id] = 1 }
END {
  for (i = 1; i <= id_count; i++) {
    id = ids[i]
    if (!(id in file)) {
      # Kept with the sessions of another folder, such as another worktree.
      # Where Claude named the folder some other way, only the entrypoints
      # are checked.
      if (dir != "") lines[++line_count] = id
      continue
    }
    path = file[id]
    read = 0; has_entrypoint = 0; entrypoint = ""; original = ""; has_user = 0; first = ""
    while (read < head && (getline line < path) > 0) {
      read += length(line) + 1
      if (!has_entrypoint && index(line, "\"entrypoint\":\"")) {
        has_entrypoint = 1
        entrypoint = value(line, "\"entrypoint\":\"")
      }
      # `/branch` marks the records a fork copied with the session they came
      # from; `--fork-session` does not, but the copies keep their ids, so
      # the id of the first message tells a fork from the others.
      if (original == "") original = value(line, "\"forkedFrom\":{\"sessionId\":\"")
      if (!has_user && index(line, "\"type\":\"user\"")) {
        has_user = 1
        first = value(line, "\"uuid\":\"")
      }
    }
    close(path)
    if (has_entrypoint && entrypoint != "cli" && !paseo_names(id)) lines[++line_count] = id
    # Kept with a worktree Claude made in this folder, unless that worktree
    # is gone, which the shell checks.
    else if (dir != "" && index(path, dir "/") != 1) print id " " path
    if (original != "") lines[++line_count] = "fork\t" id "\t" original
    if (first != "") lines[++line_count] = "first\t" id "\t" first "\t" ((path in made) ? made[path] : 0)
  }
  print ""
  for (i = 1; i <= line_count; i++) print lines[i]
}"#;

/// Reads what the scripts in [`sessions_to_leave_out`] print: the id of a
/// session to leave out, `worktree`, the id and the last `"cwd":"…"` of
/// one kept with a worktree, `fork`, the id of a fork and of the session it
/// was forked from, or `first`, the id of a session, of its first message,
/// and when its transcript was made in seconds (0 where unknown), separated
/// by tabs.
fn parse_sorted_sessions(output: &str) -> SortedSessions {
    let mut sorted = SortedSessions::default();
    for line in output.lines().map(str::trim) {
        match line.split('\t').collect::<Vec<_>>().as_slice() {
            ["worktree", id, cwd_field] => {
                // The field is JSON, so a Windows path comes escaped.
                let cwd = serde_json::from_str::<serde_json::Value>(&format!("{{{cwd_field}}}"))
                    .ok()
                    .and_then(|value| value["cwd"].as_str().map(PathBuf::from));
                if let Some(cwd) = cwd {
                    sorted.in_worktrees.insert(id.to_string(), cwd);
                }
            }
            ["fork", id, original] if is_session_id(original) && id != original => {
                sorted
                    .forked_from
                    .insert(id.to_string(), original.to_string());
            }
            ["first", id, message, made] if is_session_id(message) => {
                // Without a creation time there is no telling which is older.
                if let Some(made) = made.parse::<u64>().ok().filter(|seconds| *seconds > 0) {
                    sorted.first_messages.insert(
                        id.to_string(),
                        (
                            message.to_string(),
                            SystemTime::UNIX_EPOCH + Duration::from_secs(made),
                        ),
                    );
                }
            }
            [id] if !id.is_empty() => {
                sorted.left_out.insert(id.to_string());
            }
            _ => {}
        }
    }
    sorted
}

/// The name of the folder in `~/.claude/projects` that Claude keeps the
/// sessions started in `root` in: the path with every character other than
/// a letter or digit turned into `-`.
fn project_dir_name(root: &Path) -> String {
    root.to_string_lossy()
        .chars()
        .map(|char| {
            if char.is_ascii_alphanumeric() {
                char
            } else {
                '-'
            }
        })
        .collect()
}

pub(crate) fn is_session_id(id: &str) -> bool {
    claude_index::is_session_id(id)
}

fn session_from_info(info: AgentSessionInfo, folder: &RemoteFolder) -> ClaudeSession {
    let modified = info
        .updated_at
        .map(SystemTime::from)
        .unwrap_or(SystemTime::UNIX_EPOCH);
    let title = info
        .title
        .map(|title| title.to_string())
        .unwrap_or_default();
    ClaudeSession {
        id: info.session_id.0.to_string(),
        // The adapter was asked for this folder's sessions, and the sidebar
        // groups them under the project by this path.
        cwd: folder.root.clone(),
        title: claude_sessions::one_line_title(&title),
        created: info.created_at.map(SystemTime::from).unwrap_or(modified),
        modified,
        git_branch: None,
        forked: false,
        forked_from: None,
        stats: SessionStats::default(),
        path: None,
        host: Some(folder.host.clone()),
        agent: claude_sessions::Agent::Claude,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use remote::SshConnectionOptions;

    #[test]
    fn test_parse_sorted_sessions() {
        let output = concat!(
            "worktree\ta1\t\"cwd\":\"/home/me/app/.claude/worktrees/plan\"\n",
            "worktree\tb2\t\"cwd\":\"C:\\\\Users\\\\me\\\\app\\\\.claude\\\\worktrees\\\\fix\"\r\n",
            "c3\n",
            "fork\td4\ta1\r\n",
            "fork\te5\tnot an id; rm\n",
            "first\td4\tb2\t1793600000\n",
            "first\tc3\tb3\t0\n",
            "fork\ta1\ta1\n",
            "\n",
        );
        let sorted = parse_sorted_sessions(output);
        assert_eq!(sorted.left_out, HashSet::from_iter(["c3".to_string()]));
        assert_eq!(
            sorted.in_worktrees.get("a1"),
            Some(&PathBuf::from("/home/me/app/.claude/worktrees/plan"))
        );
        assert_eq!(
            sorted.in_worktrees.get("b2"),
            Some(&PathBuf::from(r"C:\Users\me\app\.claude\worktrees\fix"))
        );
        // A line that doesn't name a session, or names the fork itself as
        // its original, is ignored.
        assert_eq!(
            sorted.forked_from,
            HashMap::from_iter([("d4".to_string(), "a1".to_string())])
        );
        assert_eq!(
            sorted.first_messages,
            HashMap::from_iter([(
                "d4".to_string(),
                (
                    "b2".to_string(),
                    SystemTime::UNIX_EPOCH + Duration::from_secs(1793600000)
                )
            )])
        );
    }

    #[test]
    fn test_lists_have_a_reader() {
        let now = Instant::now();
        assert!(lists_have_a_reader(true, None, now));
        assert!(!lists_have_a_reader(false, None, now));
        // A `zed claude` command counts for a minute, as someone at the Mac
        // does.
        assert!(lists_have_a_reader(false, Some(now), now + Duration::from_secs(59)));
        assert!(!lists_have_a_reader(false, Some(now), now + Duration::from_secs(60)));
    }

    #[test]
    fn test_history_list_wait() {
        let now = Instant::now();
        let later = now + Duration::from_secs(40);
        // A list that is wanted or due starts at once while someone uses
        // this Mac.
        assert_eq!(history_list_wait(true, later, now, true), None);
        assert_eq!(history_list_wait(false, now, now, true), None);
        assert_eq!(
            history_list_wait(false, later, now, true),
            Some(Duration::from_secs(40))
        );
        // While nobody does, as when the Mac wakes with its lid closed and
        // connects again, it waits, and the loop looks again soon.
        assert_eq!(history_list_wait(true, later, now, false), Some(POLL_INTERVAL));
        assert_eq!(history_list_wait(false, now, now, false), Some(POLL_INTERVAL));
        assert_eq!(
            history_list_wait(false, later, now, false),
            Some(Duration::from_secs(40))
        );
    }

    /// Five projects on one host want their folder's list at the same
    /// moment, as when the connection to the host comes back, two of them
    /// the same folder in two windows, and one project on another host.
    #[gpui::test]
    async fn test_a_host_lists_one_folder_at_a_time(cx: &mut gpui::TestAppContext) {
        let executor = cx.executor();
        let foreground = cx.foreground_executor().clone();
        let lists = Rc::new(RefCell::new(FolderLists::default()));
        let running = Rc::new(Cell::new(0usize));
        let most_at_once = Rc::new(Cell::new(0usize));
        let started: Rc<RefCell<Vec<String>>> = Rc::default();
        let list = |host: &str, root: &str, after: Instant, fails: bool| {
            let folder = (host.to_string(), PathBuf::from(root));
            let name = format!("{host} {root}");
            let executor = executor.clone();
            let lists = lists.clone();
            let running = running.clone();
            let most_at_once = most_at_once.clone();
            let started = started.clone();
            foreground.spawn(async move {
                let listing = async {
                    started.borrow_mut().push(name.clone());
                    let number = started.borrow().len();
                    running.set(running.get() + 1);
                    most_at_once.set(most_at_once.get().max(running.get()));
                    executor.timer(Duration::from_secs(2)).await;
                    running.set(running.get() - 1);
                    anyhow::ensure!(!fails, "the adapter didn't list the sessions in time");
                    let session = ClaudeSession {
                        id: "11111111-2222-4333-8444-555555555555".to_string(),
                        cwd: PathBuf::from("/a"),
                        title: format!("list {number}"),
                        created: SystemTime::UNIX_EPOCH,
                        modified: SystemTime::UNIX_EPOCH,
                        git_branch: None,
                        forked: false,
                        forked_from: None,
                        stats: SessionStats::default(),
                        path: None,
                        host: None,
                        agent: claude_sessions::Agent::Claude,
                    };
                    Ok(vec![session])
                };
                list_in_turn(&lists, folder, after, &executor, listing)
                    .await
                    .map(|sessions| sessions[0].title.clone())
                    .map_err(|error| error.to_string())
            })
        };
        let now = executor.now();
        let first = [
            list("devbox", "/a", now, false),
            list("devbox", "/b", now, true),
            list("devbox", "/c", now, false),
            list("devbox", "/a", now, false),
            list("mini", "/a", now, false),
        ];
        executor.run_until_parked();
        // One list on each host runs, the others wait for it.
        assert_eq!(*started.borrow(), ["devbox /a", "mini /a"]);
        executor.advance_clock(Duration::from_secs(10));
        executor.run_until_parked();
        let mut results = Vec::new();
        for task in first {
            results.push(task.await);
        }
        // The second window's project got the list the first one's started
        // after it wanted one, and the list that failed held up no other.
        assert_eq!(
            results,
            [
                Ok("list 1".to_string()),
                Err("the adapter didn't list the sessions in time".to_string()),
                Ok("list 4".to_string()),
                Ok("list 1".to_string()),
                Ok("list 2".to_string()),
            ]
        );
        assert_eq!(
            *started.borrow(),
            ["devbox /a", "mini /a", "devbox /b", "devbox /c"]
        );
        assert_eq!(most_at_once.get(), 2);

        // A project that wants a list later, as when a session started in
        // its folder, has the folder listed again, and the list that failed
        // left nothing to take.
        let later = executor.now();
        let again = [list("devbox", "/a", later, false), list("devbox", "/b", now, false)];
        executor.advance_clock(Duration::from_secs(10));
        executor.run_until_parked();
        let mut results = Vec::new();
        for task in again {
            results.push(task.await);
        }
        assert_eq!(results, [Ok("list 5".to_string()), Ok("list 6".to_string())]);
        // The other window's project, whose own list is older than that
        // one, takes it when its next list is due.
        let due = list("devbox", "/a", now, false);
        executor.run_until_parked();
        assert_eq!(due.await, Ok("list 5".to_string()));
        assert_eq!(started.borrow().len(), 6);
    }

    #[test]
    fn test_remote_cache_keeps_sessions_without_the_password() {
        let options = RemoteConnectionOptions::Ssh(SshConnectionOptions {
            host: "192.168.1.250".to_string().into(),
            username: Some("me".to_string()),
            password: Some("secret".to_string()),
            ..SshConnectionOptions::default()
        });
        let folder = RemoteFolder {
            host: options.display_name(),
            root: PathBuf::from("C:\\Users\\me\\work"),
            options,
        };
        let session = ClaudeSession {
            id: "11111111-2222-4333-8444-555555555555".to_string(),
            cwd: folder.root.clone(),
            title: "fix the build".to_string(),
            created: SystemTime::UNIX_EPOCH,
            modified: SystemTime::UNIX_EPOCH,
            git_branch: None,
            forked: false,
            forked_from: None,
            stats: SessionStats::default(),
            path: None,
            host: Some(folder.host.clone()),
            agent: claude_sessions::Agent::Claude,
        };
        let mut cache = RemoteCache::default();
        assert!(cache.remember(&folder, std::slice::from_ref(&session)));
        assert!(!cache.remember(&folder, std::slice::from_ref(&session)));
        assert_eq!(cache.folders.len(), 1);

        let json = serde_json::to_string(&cache).unwrap();
        assert!(!json.contains("secret"));
        let loaded: RemoteCache = serde_json::from_str(&json).unwrap();
        let key = (folder.host.clone(), folder.root.clone());
        assert_eq!(loaded.sessions().get(&key), Some(&vec![session]));
        let Some(RemoteConnectionOptions::Ssh(ssh)) = loaded.options(&folder.host, &folder.root)
        else {
            panic!("the cache should know how to connect to the folder");
        };
        assert_eq!(ssh.username.as_deref(), Some("me"));
        assert_eq!(ssh.password, None);
        assert_eq!(loaded.options(&folder.host, Path::new("/elsewhere")), None);
    }

    #[test]
    fn test_is_folder_session() {
        let agents = r#"[
          {"pid":2269,"id":"28c30812","cwd":"/home/ubuntu/Dev/python/next-ai-draw-io/.claude/worktrees/mcp-canvas-shell","kind":"background","startedAt":1791676999325,"sessionId":"28c30812-5888-4e2b-be2e-2c65264c11ab","status":"busy"},
          {"pid":118416,"id":"51e5c805","cwd":"/home/ubuntu/Dev/python/next-ai-draw-io","kind":"background","startedAt":1791688663763,"sessionId":"51e5c805-977e-49c9-9d34-60009513f13a","status":"idle"},
          {"pid":118697,"id":"b03a2771","cwd":"/home/ubuntu/Dev/tmp","kind":"background","startedAt":1791701964758,"sessionId":"b03a2771-ba77-4b22-8802-a7ccf9e14a3e","status":"idle"}
        ]"#;
        let parse =
            || claude_sessions::parse_running_sessions(agents.as_bytes(), b"", "devbox").unwrap();

        let in_folder = |root: &str| {
            let mut ids: Vec<String> = parse()
                .into_iter()
                .filter(|(_, session)| is_folder_session(session, Path::new(root)))
                .map(|(id, _)| id)
                .collect();
            ids.sort();
            ids
        };
        let ids = in_folder("/home/ubuntu/Dev/python/next-ai-draw-io");
        assert_eq!(
            ids,
            [
                "28c30812-5888-4e2b-be2e-2c65264c11ab",
                "51e5c805-977e-49c9-9d34-60009513f13a"
            ]
        );

        // A parent folder isn't the project of the folders below it.
        assert!(in_folder("/home/ubuntu/Dev").is_empty());
    }

    #[test]
    fn test_project_dir_name() {
        assert_eq!(
            project_dir_name(Path::new("/Volumes/Data/Dev/python/next-ai-draw-io")),
            "-Volumes-Data-Dev-python-next-ai-draw-io"
        );
        assert_eq!(
            project_dir_name(Path::new("/work/app/.claude/worktrees/fix_1")),
            "-work-app--claude-worktrees-fix-1"
        );
        assert_eq!(
            project_dir_name(Path::new(r"C:\Users\me\app")),
            "C--Users-me-app"
        );
    }

    /// The registry script prints each registry file, and after one with a
    /// job id the job file's fields that tell its turn, which
    /// `parse_running_sessions` reads.
    #[cfg(unix)]
    #[test]
    fn test_registry_script_prints_job_lines() {
        let home = tempfile::tempdir().unwrap();
        let sessions = home.path().join(".claude/sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        std::fs::write(
            sessions.join("17000.json"),
            r#"{"pid":17000,"sessionId":"s2","cwd":"/work","kind":"bg","entrypoint":"cli","status":"idle","jobId":"2f84d5e1"}"#,
        )
        .unwrap();
        std::fs::write(
            sessions.join("16704.json"),
            r#"{"pid":16704,"sessionId":"s1","cwd":"/work","kind":"interactive","entrypoint":"cli","status":"idle"}"#,
        )
        .unwrap();
        let job = home.path().join(".claude/jobs/2f84d5e1");
        std::fs::create_dir_all(&job).unwrap();
        std::fs::write(
            job.join("state.json"),
            "{\n  \"state\": \"blocked\",\n  \"tempo\": \"blocked\",\n  \"needs\": \"pick \\\"A\\\" or B\",\n  \"output\": \"a long answer\",\n  \"updatedAt\": \"2026-10-23T00:05:10.378Z\"\n}\n",
        )
        .unwrap();
        let (success, output) = run_script(READ_REGISTRY_SH, home.path());
        assert!(success, "{output}");
        assert_eq!(output.lines().count(), 3, "{output}");
        assert!(!output.contains("a long answer"), "{output}");
        let agents = br#"[{"pid":17000,"id":"2f84d5e1","cwd":"/work","kind":"background","sessionId":"s2","status":"idle"},
            {"pid":16704,"cwd":"/work","kind":"interactive","sessionId":"s1","status":"idle"}]"#;
        let live =
            claude_sessions::parse_running_sessions(agents, output.as_bytes(), "devbox").unwrap();
        let job = live["s2"].job.clone().unwrap();
        assert_eq!(job.state.as_deref(), Some("blocked"));
        assert_eq!(job.needs.as_deref(), Some(r#"pick "A" or B"#));
        assert!(job.updated_at.is_some());
        assert_eq!(live["s1"].job, None);

        // No registry file at all still succeeds.
        let empty = tempfile::tempdir().unwrap();
        let (success, output) = run_script(READ_REGISTRY_SH, empty.path());
        assert!(success);
        assert_eq!(output, "");

        // More sessions start no more programs (four for each before
        // 2026-11-19), and a session whose job file isn't there has no job
        // line.
        let programs = ["awk", "cat", "grep", "paste", "sed", "tr"];
        let started = started_programs(READ_REGISTRY_SH, home.path(), &programs);
        for pid in 18000..18010 {
            std::fs::write(
                sessions.join(format!("{pid}.json")),
                format!(
                    r#"{{"pid":{pid},"sessionId":"s{pid}","cwd":"/work","kind":"bg","entrypoint":"cli","status":"busy","jobId":"job{pid}"}}"#
                ),
            )
            .unwrap();
        }
        assert_eq!(
            started_programs(READ_REGISTRY_SH, home.path(), &programs),
            started
        );
        let (success, output) = run_script(READ_REGISTRY_SH, home.path());
        assert!(success, "{output}");
        assert_eq!(output.lines().count(), 13, "{output}");
        assert_eq!(output.matches("job\t").count(), 1, "{output}");
    }

    /// The registry script tells which of a host's plain Claudes `zed-term`
    /// keeps, by the keeper's state files, and how their turns ended.
    #[cfg(unix)]
    #[test]
    fn test_registry_script_tells_the_plain_sessions_zed_term_keeps() {
        let home = tempfile::tempdir().unwrap();
        let sessions = home.path().join(".claude/sessions");
        let kept = home.path().join(".cache/zed-term/claude");
        let turns = home.path().join(".cache/zed-claude/turns");
        for folder in [&sessions, &kept, &turns] {
            std::fs::create_dir_all(folder).unwrap();
        }
        // This test stands in for a Claude, and what started it for its
        // keeper.
        let pid = std::process::id();
        let parent = std::os::unix::process::parent_id();
        std::fs::write(
            sessions.join(format!("{pid}.json")),
            format!(
                r#"{{"pid":{pid},"sessionId":"s1","cwd":"/work","kind":"interactive","entrypoint":"cli","status":"idle"}}"#
            ),
        )
        .unwrap();
        let state = |keeper: u32, pid: u32, session: &str| {
            format!("session={session}\nstatus=idle\nsince=0\ntabs=1\npid={pid}\nkeeper={keeper}\nfolder=/work\n")
        };
        std::fs::write(kept.join("claude-kept"), state(parent, pid, "s1")).unwrap();
        // A state file from before a boot, whose pid another process has now.
        std::fs::write(kept.join("claude-stale"), state(parent.wrapping_add(1), pid, "s2")).unwrap();
        // One whose Claude hasn't started yet, and what lies beside them.
        std::fs::write(kept.join("claude-starting"), state(parent, 0, "s3")).unwrap();
        std::fs::write(kept.join("claude-kept.env"), "export A=1\n").unwrap();
        std::fs::write(kept.join("s1.lock"), "").unwrap();
        std::fs::write(
            turns.join("s1"),
            "{\"state\":\"blocked\",\"tempo\":\"blocked\",\"needs\":\"pick \\\"A\\\" or B\",\"turn\":\"t1\"}\n",
        )
        .unwrap();
        std::fs::write(turns.join("s2"), "{\"state\":\"done\"}\n").unwrap();
        let (success, output) = run_script(READ_REGISTRY_SH, home.path());
        assert!(success, "{output}");
        let lines = |start: &str| output.lines().filter(|line| line.starts_with(start)).count();
        assert_eq!(lines("kept\t"), 1, "{output}");
        assert_eq!(lines("turn\t"), 1, "{output}");
        let agents = format!(
            r#"[{{"pid":{pid},"cwd":"/work","kind":"interactive","sessionId":"s1","status":"idle"}}]"#
        );
        let live = claude_sessions::parse_running_sessions(
            agents.as_bytes(),
            output.as_bytes(),
            "devbox",
        )
        .unwrap();
        assert!(live["s1"].plain && live["s1"].background);
        assert_eq!(live["s1"].job_id, "claude-kept");
        let job = live["s1"].job.clone().unwrap();
        assert_eq!(job.needs.as_deref(), Some(r#"pick "A" or B"#));
    }

    #[test]
    fn test_windows_registry_script_prints_job_lines() {
        let script = read_registry_powershell();
        assert!(script.starts_with(UTF8_OUTPUT));
        assert!(script.contains(r"Join-Path '.claude\jobs'"), "{script}");
        assert!(script.contains("\"job`t$job`t\""), "{script}");
        assert!(script.contains("ConvertTo-Json -Compress"), "{script}");
    }

    /// Runs a host script here, with `home` as the home folder.
    #[cfg(unix)]
    fn run_script(script: &str, home: &Path) -> (bool, String) {
        let output = futures::executor::block_on(
            util::command::new_command("sh")
                .arg("-c")
                .arg(script)
                .env("HOME", home)
                .output(),
        )
        .unwrap();
        (
            output.status.success(),
            String::from_utf8_lossy(&output.stdout).into_owned(),
        )
    }

    /// A transcript whose records name `cwds` in order.
    #[cfg(unix)]
    fn write_transcript(dir: &Path, id: &str, cwds: &[&Path], entrypoint: &str) {
        std::fs::create_dir_all(dir).unwrap();
        let mut lines = vec![format!(r#"{{"type":"user","entrypoint":"{entrypoint}"}}"#)];
        lines.extend(
            cwds.iter()
                .map(|cwd| format!(r#"{{"type":"user","cwd":"{}"}}"#, cwd.display())),
        );
        std::fs::write(dir.join(format!("{id}.jsonl")), lines.join("\n")).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn test_host_scripts_on_worktrees() {
        let home = tempfile::tempdir().unwrap();
        let root = home.path().join("app");
        let kept = root.join(".claude/worktrees/kept");
        let gone = root.join(".claude/worktrees/gone");
        std::fs::create_dir_all(&kept).unwrap();
        let projects = home.path().join(".claude/projects");
        let dir_name = project_dir_name(&root);
        let in_root = projects.join(&dir_name);
        let in_kept = projects.join(format!("{dir_name}--claude-worktrees-kept"));
        let in_gone = projects.join(format!("{dir_name}--claude-worktrees-gone"));
        // Each session starts in the project's folder and moves on.
        write_transcript(&in_root, "aaaaaaaa-1", &[&root], "cli");
        write_transcript(&in_root, "bbbbbbbb-1", &[&root], "sdk-cli");
        // Paseo's sessions say `sdk-cli` too; its agent records name them.
        write_transcript(&in_root, "babababa-1", &[&root], "sdk-cli");
        let paseo = home.path().join(".paseo/agents/home-app");
        std::fs::create_dir_all(&paseo).unwrap();
        std::fs::write(
            paseo.join("agent-1.json"),
            r#"{"persistence": {"provider": "claude", "sessionId": "babababa-1"}}"#,
        )
        .unwrap();
        write_transcript(&in_kept, "cccccccc-1", &[&root, &kept], "cli");
        write_transcript(&in_gone, "dddddddd-1", &[&root, &gone], "cli");
        // A fork, whose copied records name the session it came from, and
        // one `--fork-session` made, whose copies only keep their ids.
        std::fs::write(
            in_root.join("ffffffff-1.jsonl"),
            concat!(
                r#"{"type":"mode","sessionId":"ffffffff-1"}"#,
                "\n",
                r#"{"parentUuid":null,"type":"user","entrypoint":"cli","uuid":"0a0a0a0a-1","forkedFrom":{"sessionId":"aaaaaaaa-1","messageUuid":"0a0a0a0a-1"}}"#,
                "\n",
                r#"{"parentUuid":"0a0a0a0a-1","type":"user","uuid":"0b0b0b0b-1","forkedFrom":{"sessionId":"aaaaaaaa-1","messageUuid":"0b0b0b0b-1"}}"#,
            ),
        )
        .unwrap();
        std::fs::write(
            in_root.join("abababab-1.jsonl"),
            concat!(
                r#"{"type":"file-history-snapshot","messageId":"0a0a0a0a-1"}"#,
                "\n",
                r#"{"parentUuid":null,"type":"user","entrypoint":"cli","uuid":"0a0a0a0a-1"}"#,
            ),
        )
        .unwrap();
        // A first message longer than the start that is read, as one with a
        // pasted image: its id comes after the text. Before 2026-11-18 the
        // start was cut at `HEAD_BYTES`, and such a session had no first
        // message (3 of 1035 on the devbox).
        std::fs::write(
            in_root.join("cdcdcdcd-1.jsonl"),
            format!(
                r#"{{"type":"user","entrypoint":"cli","message":{{"content":"{}"}},"uuid":"0c0c0c0c-1"}}"#,
                "a".repeat(HEAD_BYTES as usize + 1000)
            ),
        )
        .unwrap();

        // Both worktrees are reported, the removed one too, and the script
        // succeeds.
        let (success, output) = run_script(&worktree_folders_script(&dir_name), home.path());
        assert!(success);
        let mut folders = output.lines().collect::<Vec<_>>();
        folders.sort();
        assert_eq!(folders, [gone.to_str().unwrap(), kept.to_str().unwrap()]);

        // The kept worktree's session stays there; the removed one's goes
        // back to the project's folder; `claude -p` runs and unknown
        // sessions are left out, Paseo's are kept.
        let ids = [
            "aaaaaaaa-1",
            "bbbbbbbb-1",
            "babababa-1",
            "cccccccc-1",
            "dddddddd-1",
            "eeeeeeee-1",
            "ffffffff-1",
            "abababab-1",
            "cdcdcdcd-1",
        ];
        let (success, output) = run_script(&leave_out_script(&dir_name, &ids), home.path());
        assert!(success);
        let sorted = parse_sorted_sessions(&output);
        assert_eq!(
            sorted.left_out,
            HashSet::from_iter(["bbbbbbbb-1".to_string(), "eeeeeeee-1".to_string()])
        );
        assert_eq!(
            sorted.in_worktrees,
            HashMap::from_iter([("cccccccc-1".to_string(), kept)])
        );
        assert_eq!(
            sorted.forked_from,
            HashMap::from_iter([("ffffffff-1".to_string(), "aaaaaaaa-1".to_string())])
        );
        let first_messages: HashMap<String, String> = sorted
            .first_messages
            .iter()
            .map(|(id, (message, made))| {
                assert!(*made > SystemTime::UNIX_EPOCH);
                (id.clone(), message.clone())
            })
            .collect();
        assert_eq!(
            first_messages,
            HashMap::from_iter([
                ("ffffffff-1".to_string(), "0a0a0a0a-1".to_string()),
                ("abababab-1".to_string(), "0a0a0a0a-1".to_string()),
                ("cdcdcdcd-1".to_string(), "0c0c0c0c-1".to_string()),
            ])
        );
    }

    /// Runs a host script here like [`run_script`] and counts the programs
    /// named in `programs` that it starts: a stand-in of each comes first in
    /// the `PATH`, notes its run and goes on to the real program.
    #[cfg(unix)]
    fn started_programs(script: &str, home: &Path, programs: &[&str]) -> usize {
        use std::os::unix::fs::PermissionsExt as _;
        let stand_ins = tempfile::tempdir().unwrap();
        let started = stand_ins.path().join("started");
        let path = std::env::var_os("PATH").unwrap();
        for program in programs {
            let Some(real) = std::env::split_paths(&path)
                .map(|folder| folder.join(program))
                .find(|real| real.is_file())
            else {
                continue;
            };
            let stand_in = stand_ins.path().join(program);
            std::fs::write(
                &stand_in,
                format!(
                    "#!/bin/sh\necho >> '{}'\nexec '{}' \"$@\"\n",
                    started.display(),
                    real.display()
                ),
            )
            .unwrap();
            std::fs::set_permissions(&stand_in, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let mut folders = vec![stand_ins.path().to_path_buf()];
        folders.extend(std::env::split_paths(&path));
        let output = futures::executor::block_on(
            util::command::new_command("sh")
                .arg("-c")
                .arg(script)
                .env("HOME", home)
                .env("PATH", std::env::join_paths(folders).unwrap())
                .output(),
        )
        .unwrap();
        assert!(output.status.success());
        std::fs::read_to_string(&started)
            .map(|started| started.lines().count())
            .unwrap_or(0)
    }

    /// The scripts that sort a folder's sessions run for every folder each
    /// minute, so they start the same few programs however many sessions
    /// the folder has. On 2026-11-18 they started about 29 for each
    /// session: a devbox folder with 884 sessions, 719 of them `claude -p`
    /// runs kept with a worktree, took 6.9 s and 25784 processes a minute
    /// for each Mac connected to it.
    #[cfg(unix)]
    #[test]
    fn test_host_scripts_start_no_program_for_each_session() {
        let started = |sessions: usize| {
            let home = tempfile::tempdir().unwrap();
            let root = home.path().join("app");
            let runs = root.join(".claude/worktrees/runs");
            std::fs::create_dir_all(&runs).unwrap();
            let projects = home.path().join(".claude/projects");
            let dir_name = project_dir_name(&root);
            let in_root = projects.join(&dir_name);
            let in_runs = projects.join(format!("{dir_name}--claude-worktrees-runs"));
            let mut ids = Vec::new();
            for index in 0..sessions {
                let typed = format!("aaaaaaaa-{index}");
                write_transcript(&in_root, &typed, &[&root], "cli");
                let run = format!("bbbbbbbb-{index}");
                write_transcript(&in_runs, &run, &[&root, &runs], "sdk-cli");
                ids.extend([typed, run]);
            }
            let ids: Vec<&str> = ids.iter().map(String::as_str).collect();
            let programs = [
                "awk", "cat", "grep", "head", "ls", "sed", "stat", "tail", "xargs",
            ];
            let script = leave_out_script(&dir_name, &ids);
            let (success, output) = run_script(&script, home.path());
            assert!(success);
            assert_eq!(parse_sorted_sessions(&output).left_out.len(), sessions);
            started_programs(&script, home.path(), &programs)
                + started_programs(&worktree_folders_script(&dir_name), home.path(), &programs)
        };
        assert_eq!(started(2), started(12));
    }

    #[test]
    fn test_originals_by_first_message() {
        // When each transcript was made; the original can have been used
        // after its forks, which doesn't matter.
        let first_messages = HashMap::from_iter(
            [
                ("f1", "m1", 30),
                ("a1", "m1", 10),
                ("f2", "m1", 20),
                ("b1", "m2", 15),
                // Made in the same second: no telling which is older.
                ("c1", "m3", 40),
                ("c2", "m3", 40),
            ]
            .map(|(id, message, made)| {
                (
                    id.to_string(),
                    (
                        message.to_string(),
                        SystemTime::UNIX_EPOCH + Duration::from_secs(made),
                    ),
                )
            }),
        );
        assert_eq!(
            originals_by_first_message(&first_messages),
            HashMap::from_iter([
                ("f1".to_string(), "a1".to_string()),
                ("f2".to_string(), "a1".to_string()),
            ])
        );
    }

    /// One script searches every folder of a host, and starts programs
    /// only for the transcripts that have the query. Before 2026-11-19
    /// each folder had a command of its own and each transcript four
    /// programs: 15 commands and about 1370 processes for a search over
    /// the 15 folders of a test host.
    #[cfg(unix)]
    #[test]
    fn test_search_prompts_script() {
        let home = tempfile::tempdir().unwrap();
        let root = home.path().join("app");
        let other = home.path().join("other");
        let projects = home.path().join(".claude/projects");
        let dir = projects.join(project_dir_name(&root));
        let worktree_dir =
            projects.join(format!("{}--claude-worktrees-fix", project_dir_name(&root)));
        let other_dir = projects.join(project_dir_name(&other));
        for dir in [&dir, &worktree_dir, &other_dir] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let typed = |text: &str| {
            format!(r#"{{"type":"user","promptSource":"typed","message":{{"content":"{text}"}}}}"#)
        };
        let reply =
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"Quokka facts"}]}}"#;
        std::fs::write(
            dir.join("aaaaaaaa-1.jsonl"),
            format!("{}\n{reply}\n", typed("tell me about the Quokka")),
        )
        .unwrap();
        // Only Claude's reply has the word.
        std::fs::write(
            dir.join("bbbbbbbb-1.jsonl"),
            format!("{}\n{reply}\n", typed("something else")),
        )
        .unwrap();
        std::fs::write(
            worktree_dir.join("cccccccc-1.jsonl"),
            format!("{}\n", typed("is a quokka a wallaby")),
        )
        .unwrap();
        std::fs::write(
            other_dir.join("dddddddd-1.jsonl"),
            format!("{}\n", typed("draw a QUOKKA")),
        )
        .unwrap();
        // A folder Claude has no sessions of.
        let roots = [root, other, home.path().join("empty")];
        let script = |replies: usize| {
            format!(
                "set -- quokka '{}' {replies} {}\n{}",
                message_pattern("quokka"),
                roots
                    .iter()
                    .map(|root| project_dir_name(root))
                    .collect::<Vec<_>>()
                    .join(" "),
                search_prompts_script()
            )
        };
        let yours = |text: &str| MessageMatch {
            yours: Some(text.to_string()),
            claudes: None,
        };
        // As the sidebar's own search box asks: your messages alone.
        let (success, output) = run_script(&script(0), home.path());
        assert!(success);
        assert_eq!(
            parse_prompt_matches(output.as_bytes(), "quokka"),
            HashMap::from_iter([
                ("aaaaaaaa-1".to_string(), yours("tell me about the Quokka")),
                ("cccccccc-1".to_string(), yours("is a quokka a wallaby")),
                ("dddddddd-1".to_string(), yours("draw a QUOKKA")),
            ])
        );
        // As the search window asks: Claude's texts too.
        let (success, output) = run_script(&script(REPLIES_READ), home.path());
        assert!(success);
        assert_eq!(
            parse_prompt_matches(output.as_bytes(), "quokka"),
            HashMap::from_iter([
                (
                    "aaaaaaaa-1".to_string(),
                    MessageMatch {
                        yours: Some("tell me about the Quokka".to_string()),
                        claudes: Some("Quokka facts".to_string()),
                    }
                ),
                (
                    "bbbbbbbb-1".to_string(),
                    MessageMatch {
                        yours: None,
                        claudes: Some("Quokka facts".to_string()),
                    }
                ),
                ("cccccccc-1".to_string(), yours("is a quokka a wallaby")),
                ("dddddddd-1".to_string(), yours("draw a QUOKKA")),
            ])
        );

        // Transcripts without the query start no program of their own.
        let programs = ["grep", "awk"];
        let started = started_programs(&script(REPLIES_READ), home.path(), &programs);
        for index in 0..10 {
            std::fs::write(
                dir.join(format!("eeeeeeee-{index}.jsonl")),
                format!("{}\n", typed("something else")),
            )
            .unwrap();
        }
        assert_eq!(
            started_programs(&script(REPLIES_READ), home.path(), &programs),
            started
        );
    }

    /// What counts as a match in a transcript: the text of a message you
    /// typed and a text of Claude's. The folder every record names, a tool
    /// call, a tool's result and what Claude Code adds to a conversation
    /// don't, and the first records that do are the ones shown. Until
    /// 2026-11-22 the first record you typed with the query anywhere in it
    /// was taken, so a search for "tmp" found every session of a folder
    /// named so by its first message.
    #[cfg(unix)]
    #[test]
    fn test_search_prompts_script_finds_the_text_of_messages() {
        let home = tempfile::tempdir().unwrap();
        // The folder's path has the word.
        let root = home.path().join("numbat");
        let dir = home
            .path()
            .join(".claude/projects")
            .join(project_dir_name(&root));
        std::fs::create_dir_all(&dir).unwrap();
        let cwd = root.display().to_string();
        let typed = |text: &str| {
            format!(
                r#"{{"type":"user","cwd":"{cwd}","promptSource":"typed","message":{{"role":"user","content":"{text}"}}}}"#
            )
        };
        let said = |text: &str| {
            format!(
                r#"{{"type":"assistant","cwd":"{cwd}","message":{{"role":"assistant","content":[{{"type":"text","text":"{text}"}}]}}}}"#
            )
        };
        let tool_call = format!(
            r#"{{"type":"assistant","cwd":"{cwd}","message":{{"role":"assistant","content":[{{"type":"tool_use","name":"Write","input":{{"file_path":"/tmp/numbat.txt","content":"a numbat","text":"a numbat"}}}}]}}}}"#
        );
        let tool_result = format!(
            r#"{{"type":"user","cwd":"{cwd}","message":{{"role":"user","content":[{{"tool_use_id":"t1","type":"tool_result","content":"wrote a numbat"}}]}}}}"#
        );
        let added = format!(
            r#"{{"type":"user","cwd":"{cwd}","isMeta":true,"message":{{"role":"user","content":"a note about the numbat"}}}}"#
        );
        // No message has the word: only the folder, a tool call, its
        // result and a note of Claude Code's.
        std::fs::write(
            dir.join("aaaaaaaa-1.jsonl"),
            [
                typed("hello"),
                tool_call.clone(),
                tool_result.clone(),
                added,
                said("Done."),
            ]
            .join("\n"),
        )
        .unwrap();
        // The second message of yours and the second text of Claude's
        // have it, after tool calls that have it too, and a quote before
        // the word doesn't end the text.
        std::fs::write(
            dir.join("bbbbbbbb-1.jsonl"),
            [
                typed("hello"),
                said("Hi."),
                tool_call.clone(),
                tool_call.clone(),
                tool_call.clone(),
                tool_call,
                tool_result,
                typed(r#"is \"it\" a Numbat\nor not"#),
                said(r#"A \"NUMBAT\" eats termites."#),
                typed("more about the numbat"),
                said("The numbat again."),
            ]
            .join("\n"),
        )
        .unwrap();
        // A message longer than a record that comes back: the session
        // counts, with no text of yours to show.
        std::fs::write(
            dir.join("cccccccc-1.jsonl"),
            typed(&format!("{} numbat", "x".repeat(MATCH_BYTES as usize))),
        )
        .unwrap();
        let script = format!(
            "set -- numbat '{}' {REPLIES_READ} {} {}\n{}",
            message_pattern("numbat"),
            project_dir_name(&root),
            // A folder of this machine is named by its whole path.
            dir.display(),
            search_prompts_script()
        );
        let (success, output) = run_script(&script, home.path());
        assert!(success);
        assert_eq!(
            output
                .lines()
                .filter(|line| !line.is_empty())
                .map(|line| line.split('\t').take(2).collect::<Vec<_>>().join(" "))
                .collect::<Vec<_>>(),
            [
                "bbbbbbbb-1 you",
                "bbbbbbbb-1 claude",
                "bbbbbbbb-1 claude",
                "cccccccc-1 you",
                "bbbbbbbb-1 you",
                "bbbbbbbb-1 claude",
                "bbbbbbbb-1 claude",
                "cccccccc-1 you",
            ],
            "the folder by its name, then by its path"
        );
        assert_eq!(
            parse_prompt_matches(output.as_bytes(), "numbat"),
            HashMap::from_iter([
                (
                    "bbbbbbbb-1".to_string(),
                    MessageMatch {
                        yours: Some("is \"it\" a Numbat".to_string()),
                        claudes: Some("A \"NUMBAT\" eats termites.".to_string()),
                    }
                ),
                (
                    "cccccccc-1".to_string(),
                    MessageMatch {
                        yours: Some(String::new()),
                        claudes: None,
                    }
                ),
            ])
        );
    }

    /// A record of Claude's can have the word in a tool call alone, when
    /// Claude Code writes a text and a call into one record: it is no
    /// match, and the next records are read.
    #[test]
    fn test_a_record_that_matches_in_a_tool_call_alone_is_no_match() {
        let both = r#"{"type":"assistant","message":{"content":[{"type":"text","text":"Writing it."},{"type":"tool_use","name":"Write","input":{"text":"a numbat"}}]}}"#;
        let text = r#"{"type":"assistant","message":{"content":[{"type":"text","text":"The Numbat is small."}]}}"#;
        let output = format!("\naaaaaaaa-1\tclaude\t{both}\n\naaaaaaaa-1\tclaude\t{text}\n$(id)\tyou\t{text}\n");
        assert_eq!(
            parse_prompt_matches(output.as_bytes(), "numbat"),
            HashMap::from_iter([(
                "aaaaaaaa-1".to_string(),
                MessageMatch {
                    yours: None,
                    claudes: Some("The Numbat is small.".to_string()),
                }
            )])
        );
        assert_eq!(
            parse_prompt_matches(format!("aaaaaaaa-1\tclaude\t{both}\n").as_bytes(), "numbat"),
            HashMap::default()
        );
    }

    /// The index (`claude_index`), which Zed keeps of this machine's
    /// transcripts and `zed-term` of a host's, and the script of a host
    /// without `zed-term` give the same answer for the same files, for
    /// the sidebar's box, which asks for your messages alone, and for the
    /// search window. They differ where the script reads less: it looks at
    /// three of a transcript's records of Claude's that may have the
    /// text, and at 64 KB of a record.
    #[cfg(unix)]
    #[test]
    fn test_the_search_of_this_machine_answers_as_the_script_does() {
        let home = tempfile::tempdir().unwrap();
        let projects = home.path().join(".claude/projects");
        let dir = projects.join("-work-numbat");
        let worktree_dir = projects.join("-work-numbat--claude-worktrees-fix");
        let other_dir = projects.join("-work-other");
        for dir in [&dir, &worktree_dir, &other_dir] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let typed = |source: &str, text: &str| {
            format!(
                r#"{{"type":"user","cwd":"/work/numbat","message":{{"role":"user","content":"{text}"}},"promptSource":"{source}"}}"#
            )
        };
        let said = |text: &str| {
            format!(
                r#"{{"type":"assistant","cwd":"/work/numbat","message":{{"role":"assistant","content":[{{"type":"text","text":"{text}"}}]}}}}"#
            )
        };
        let tool_call = r#"{"type":"assistant","cwd":"/work/numbat","message":{"role":"assistant","content":[{"type":"tool_use","name":"Write","input":{"content":"a numbat","text":"a numbat"}}]}}"#.to_string();
        let text_and_call = r#"{"type":"assistant","cwd":"/work/numbat","message":{"content":[{"type":"text","text":"Writing it."},{"type":"tool_use","name":"Write","input":{"text":"a numbat"}}]}}"#.to_string();
        let tool_result = r#"{"type":"user","cwd":"/work/numbat","message":{"role":"user","content":[{"tool_use_id":"t1","type":"tool_result","content":"wrote a numbat"}]}}"#.to_string();
        let request = format!(
            r#"{{"type":"api-request-blob","message":{{"role":"user","content":"about the numbat {}"}}}}"#,
            "x".repeat(70_000)
        );
        let transcripts: [(&Path, &str, Vec<String>); 7] = [
            (
                &dir,
                "aaaaaaaa-1",
                vec![
                    typed("typed", "hello"),
                    request.clone(),
                    tool_call.clone(),
                    tool_result,
                    said("Done."),
                ],
            ),
            (
                &dir,
                "bbbbbbbb-1",
                vec![
                    typed("typed", "hello"),
                    said("Hi."),
                    tool_call,
                    text_and_call.clone(),
                    typed("queued", r#"is \"it\" a Numbat\nor not"#),
                    said(r#"A \"NUMBAT\" eats termites."#),
                    typed("typed", "more about the numbat"),
                    said("The numbat again."),
                ],
            ),
            (
                &dir,
                "cccccccc-1",
                vec![
                    text_and_call.clone(),
                    text_and_call,
                    said("The numbat, at last."),
                    typed("system", "a numbat nobody typed"),
                ],
            ),
            (
                &worktree_dir,
                "dddddddd-1",
                vec![typed("typed", "这个侧边栏怎么搜索"), said("侧边栏在左边, with a numbat.")],
            ),
            (
                &other_dir,
                "eeeeeeee-1",
                vec![request, typed("typed", "the numbat of another project")],
            ),
            (&other_dir, "ffffffff-1", vec![typed("typed", "nothing"), said("Nothing.")]),
            // A message sent while Claude worked, one that Claude Code
            // sent itself, and texts with the signs a transcript writes
            // another way: a quote, a backslash and a tab.
            (
                &other_dir,
                "abababab-1",
                vec![
                    r#"{"attachment":{"type":"queued_command","prompt":"<task-notification>a wallaby</task-notification>","commandMode":"task-notification","origin":{"kind":"task-notification"}},"type":"attachment"}"#.to_string(),
                    r#"{"attachment":{"type":"queued_command","prompt":"and the wallaby too","commandMode":"prompt","origin":{"kind":"human"}},"type":"attachment"}"#.to_string(),
                    said(r#"The \"wallaby\" is in C:\\Users\\me, see a\\b and col1\tcol2."#),
                    typed("typed", r#"open c:\\users\\me\\a\\b with col1\tcol2 in it"#),
                ],
            ),
        ];
        for (dir, id, records) in &transcripts {
            std::fs::write(dir.join(format!("{id}.jsonl")), records.join("\n") + "\n").unwrap();
        }
        let index = home.path().join("index");
        let folders = [dir.clone(), other_dir.clone(), projects.join("-work-empty")];
        let mut found_nothing = Vec::new();
        for query in [
            "numbat",
            "the numbat",
            r#""it" a numbat"#,
            r#""wallaby""#,
            "wallaby too",
            "wallaby",
            r"c:\users",
            r"a\b",
            "col1\tcol2",
            "侧边栏",
            "hello",
            "x",
            "zebra",
        ] {
            for replies in [0, REPLIES_READ] {
                let script = format!(
                    "set -- '{}' '{}' {replies} {}\n{}",
                    as_json_writes(query),
                    message_pattern(query),
                    folders
                        .iter()
                        .map(|folder| folder.display().to_string())
                        .collect::<Vec<_>>()
                        .join(" "),
                    search_prompts_script()
                );
                let (success, output) = run_script(&script, home.path());
                assert!(success);
                let by_script = parse_prompt_matches(output.as_bytes(), query);
                let search = claude_index::Search::new(&index, &folders, Some(query));
                while search.search_next() {}
                let by_index: HashMap<String, MessageMatch> = search
                    .matches()
                    .into_iter()
                    .filter_map(|(id, mut found)| {
                        if replies == 0 {
                            found.claudes = None;
                            found.yours.as_ref()?;
                        }
                        Some((id, found))
                    })
                    .collect();
                assert_eq!(by_index, by_script, "{query:?} with {replies} of Claude's");
                if by_script.is_empty() {
                    found_nothing.push((query, replies));
                }
            }
        }
        // A quote is only in Claude's text, which the sidebar's box
        // doesn't ask for.
        assert_eq!(
            found_nothing,
            [
                (r#""wallaby""#, 0),
                ("x", 0),
                ("x", REPLIES_READ),
                ("zebra", 0),
                ("zebra", REPLIES_READ)
            ]
        );
    }

    /// The pattern takes the query's letters as they are, written as a
    /// transcript writes them.
    #[test]
    fn test_message_pattern() {
        assert_eq!(
            message_pattern("a.b"),
            r#""(content|text|prompt)":"([^"\\]|\\.)*a\.b"#
        );
        assert_eq!(
            message_pattern(r#"say "hi" (now)"#),
            r#""(content|text|prompt)":"([^"\\]|\\.)*say \\"hi\\" \(now\)"#
        );
        assert_eq!(
            message_pattern("限流"),
            r#""(content|text|prompt)":"([^"\\]|\\.)*限流"#
        );
    }

    /// A folder with more transcripts than one command line holds is
    /// searched like any other. With all its paths on one `grep` the
    /// command didn't start, and the folder had no match and no error.
    #[cfg(unix)]
    #[test]
    fn test_search_prompts_script_reads_more_transcripts_than_a_command_line_holds() {
        let home = tempfile::tempdir().unwrap();
        let root = home.path().join("app");
        let dir = home
            .path()
            .join(".claude/projects")
            .join(project_dir_name(&root));
        std::fs::create_dir_all(&dir).unwrap();
        // More than 3 MB of paths: a command line holds 2 MB on Linux and
        // 1 MB on macOS.
        let long_name = "0".repeat(200);
        let mut paths_len = 0;
        for index in 0..16000 {
            let path = dir.join(format!("{long_name}-{index}.jsonl"));
            paths_len += path.as_os_str().len();
            std::fs::write(path, "").unwrap();
        }
        assert!(paths_len > 3 * 1024 * 1024);
        std::fs::write(
            dir.join("aaaaaaaa-1.jsonl"),
            r#"{"type":"user","promptSource":"typed","message":{"content":"draw a quokka"}}"#,
        )
        .unwrap();
        let script = format!(
            "set -- quokka '{}' 0 {}\n{}",
            message_pattern("quokka"),
            project_dir_name(&root),
            search_prompts_script()
        );
        let (success, output) = run_script(&script, home.path());
        assert!(success);
        assert_eq!(
            parse_prompt_matches(output.as_bytes(), "quokka"),
            HashMap::from_iter([(
                "aaaaaaaa-1".to_string(),
                MessageMatch {
                    yours: Some("draw a quokka".to_string()),
                    claudes: None,
                }
            )])
        );
    }

    /// A search the next key replaced: Zed ends its `ssh`, and the script
    /// on the host reads no folder after the one it is in. It read them
    /// all, as it learns that nobody reads only when it writes, and wrote
    /// only for a match.
    #[cfg(unix)]
    #[test]
    fn test_search_prompts_script_ends_with_its_reader() {
        let home = tempfile::tempdir().unwrap();
        let roots = ["one", "two", "three"].map(|name| home.path().join(name));
        for root in &roots {
            let dir = home
                .path()
                .join(".claude/projects")
                .join(project_dir_name(root));
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("aaaaaaaa-1.jsonl"), "something else\n").unwrap();
        }
        let script = format!(
            "set -- quokka '{}' 0 {}\n{}",
            message_pattern("quokka"),
            roots
                .iter()
                .map(|root| project_dir_name(root))
                .collect::<Vec<_>>()
                .join(" "),
            search_prompts_script()
        );
        assert_eq!(
            started_programs(&script, home.path(), &["grep"]),
            3,
            "one for each folder"
        );
        // The script writes to a pipe whose reader has gone, and the
        // script around it ends well.
        let unread = format!(
            r#"mkfifo "$HOME/output"
cat "$HOME/output" > /dev/null &
exec 3> "$HOME/output"
kill $!
wait $!
(
exec >&3
{script})
true
"#
        );
        assert_eq!(started_programs(&unread, home.path(), &["grep"]), 0);
    }

    #[test]
    fn test_project_dir_name_of_a_japanese_folder() {
        // What Claude Code made in ~/.claude/projects for a folder named 日本語.
        assert_eq!(
            project_dir_name(Path::new("/home/me/g1-open/日本語")),
            "-home-me-g1-open----"
        );
    }

    #[test]
    fn test_is_session_id() {
        assert!(is_session_id("6d941493-fc03-4542-b510-6e4dcc0ffe32"));
        assert!(!is_session_id(""));
        assert!(!is_session_id("$(id)"));
    }

    #[test]
    fn test_is_closed_connection() {
        let closed = agent_client_protocol::Error::internal_error().data(serde_json::json!({
            "reason": agent_client_protocol::INCOMING_TRANSPORT_CLOSED_REASON,
            "method": "session/list",
        }));
        assert_eq!(
            adapter_error(anyhow!(closed.clone())).to_string(),
            "Claude's ACP adapter has exited"
        );
        assert!(is_closed_connection(&anyhow!(closed)));
        assert!(is_closed_connection(
            &anyhow!(
                agent_client_protocol::Error::internal_error().data(serde_json::json!({
                    "reason": agent_client_protocol::INCOMING_TRANSPORT_CLOSED_REASON,
                }))
            )
            .context("listing")
        ));
        assert!(!is_closed_connection(&anyhow!(
            agent_client_protocol::Error::internal_error()
        )));
        assert!(!is_closed_connection(&anyhow!("Incoming transport closed")));
    }
}
