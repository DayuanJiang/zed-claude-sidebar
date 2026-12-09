//! The search window: a modal like Zed's file finder that finds projects by
//! their names, sessions by their titles, and sessions by what you and
//! Claude wrote in them. Enter on a project starts a session there, as its
//! "+" does; Enter on a session opens it, as a click on its row does. The
//! sidebar's list stays as it is: the window's text never filters it.
//!
//! The user asked for it on 2026-11-22. The usage record of his two Macs
//! from 2026-11-13 to 2026-11-22 had 49 searches in the sidebar's box: each
//! began with a click on the box and ended with clicks, about a third were
//! for a project in which he then clicked "+", while the list showed every
//! session with the word in a message ("tmp" 177 sessions), and a word of
//! one of Claude's answers found nothing.

use std::{
    ops::Range,
    path::PathBuf,
    time::{Duration, Instant, SystemTime},
};

use claude_sessions::ClaudeSession;
use collections::{HashMap, HashSet};
use editor::Editor;
use gpui::{
    DismissEvent, Entity, EventEmitter, FocusHandle, Focusable, ListOffset, ListSizingBehavior,
    ListState,
    MouseMoveEvent, Pixels, Point, Subscription, Task, WeakEntity, list, prelude::*,
};
use ui::{HighlightedLabel, prelude::*, rems_from_px};
use util::{ResultExt as _, paths::PathExt as _};
use workspace::{DismissDecision, ModalView};

use crate::{
    ClaudeSidebar, machine_name, match_ranges, project_folder, project_name, relative_time, remote,
    shown_title,
    usage::{self, Via},
};

/// How many projects show before you type, the ones used last.
const RECENT_PROJECTS: usize = 8;
const MOST_PROJECTS: usize = 5;
const MOST_TITLES: usize = 8;
/// How many sessions found by their messages show before "Show all".
const MESSAGES_SHOWN: usize = 20;
/// The transcripts are searched once the typing stopped for this long, as
/// each search runs a command on every host.
const MESSAGE_SEARCH_DELAY: Duration = Duration::from_millis(300);
/// The sessions found by their messages show once every machine has
/// answered, or this long after the search began: a machine's rows that
/// came in between the rows of one that had answered before moved the
/// rows under the pointer. With 15 sessions on this machine and 15 on an
/// SSH host that answered a second later, a click on the first row's place
/// opened another session after the host's answer than before it (found
/// in review on 2026-11-22; all of the user's searches ended with a
/// click).
const MESSAGES_HELD_FOR: Duration = Duration::from_millis(1500);
/// A text longer than this isn't searched for in the messages: it goes to
/// each host as an argument of a command.
const LONGEST_MESSAGE_QUERY: usize = claude_index::LONGEST_QUERY;
/// How high the rows' part of the panel is at least while the sessions
/// found by their messages are waited for: a click where their first rows
/// are to come was a click outside the panel, which closed the window,
/// and what was typed next went into the message box behind it (review,
/// 2026-11-22).
const WAITING_ROWS_HEIGHT: f32 = 240.;
/// A line of a message starts at its beginning when the match is within
/// this many characters of it, and else this many characters before the
/// match, so that the match shows in a window 660 px wide.
const LINE_LEAD_CHARS: usize = 40;
/// The same for the line beside a title, which has less room, and for a
/// title, which has half the panel's width at most: one cut at that width
/// with the match in the part that was cut off showed no match at all
/// (review, 2026-11-22).
const BESIDE_TITLE_LEAD_CHARS: usize = 6;
const TITLE_LEAD_CHARS: usize = 16;
/// A label lays out all of its text, and a pasted line can be thousands of
/// characters long.
const LINE_CHARS: usize = 200;

/// A project the window can find: one a search in the sidebar's own box
/// shows by its name.
#[derive(Clone, Debug)]
pub(crate) struct ProjectCandidate {
    pub cwd: PathBuf,
    pub host: Option<String>,
    pub name: SharedString,
    lowered_name: String,
    /// The machine and the folder, as "devbox · ~/tmp".
    place: SharedString,
    /// When a session of the project was last used.
    last_used: Option<SystemTime>,
}

impl ProjectCandidate {
    pub fn new(
        cwd: &PathBuf,
        host: &Option<String>,
        name: SharedString,
        last_used: Option<SystemTime>,
    ) -> Self {
        Self {
            cwd: cwd.clone(),
            host: host.clone(),
            lowered_name: name.to_lowercase(),
            place: format!("{} · {}", machine_name(host), cwd.compact().display()).into(),
            name,
            last_used,
        }
    }
}

/// A session the window can find.
struct SessionCandidate {
    session: ClaudeSession,
    /// The title as the session's row shows it.
    title: SharedString,
    lowered_title: String,
    /// The project, and the machine when the sidebar lists more than one:
    /// a folder of the same name on two machines read the same.
    place: SharedString,
    running: bool,
}

/// What the window searches, as the sidebar had it when the window opened.
#[derive(Default)]
pub(crate) struct Catalog {
    projects: Vec<ProjectCandidate>,
    sessions: Vec<SessionCandidate>,
}

impl Catalog {
    /// The projects a search of the list shows by name, and their sessions
    /// that such a search can show: without the hidden ones unless they
    /// show.
    pub fn of(sidebar: &ClaudeSidebar, cx: &App) -> Self {
        let store = sidebar.store.read(cx);
        let projects = sidebar.searchable_projects.clone();
        let listed: HashSet<(&Option<String>, &PathBuf)> = projects
            .iter()
            .map(|project| (&project.host, &project.cwd))
            .collect();
        let mut machines: Vec<&Option<String>> =
            projects.iter().map(|project| &project.host).collect();
        machines.sort();
        machines.dedup();
        let several_machines = machines.len() > 1;
        let sessions = sidebar
            .ordered_sessions
            .iter()
            .filter(|session| {
                listed.contains(&(&session.host, &project_folder(&session.cwd)))
                    && (sidebar.show_hidden
                        || !sidebar.is_hidden(&session.id, &session.cwd, cx))
            })
            .map(|session| {
                let title = shown_title(session, false, &sidebar.ordered_sessions);
                SessionCandidate {
                    lowered_title: title.to_lowercase(),
                    title,
                    place: session_place(
                        &project_name(&session.host, &project_folder(&session.cwd)),
                        &session.host,
                        several_machines,
                    ),
                    running: store.live(&session.id).is_some(),
                    session: session.clone(),
                }
            })
            .collect();
        Self { projects, sessions }
    }

    /// The folders that hold the transcripts of this machine's sessions.
    fn local_folders(&self) -> Vec<PathBuf> {
        transcript_folders(self.sessions.iter().map(|candidate| &candidate.session))
    }
}

/// The folders that hold the transcripts of the sessions of this machine
/// among `sessions`. A search reads a folder's worktrees with it.
pub(crate) fn transcript_folders<'a>(
    sessions: impl Iterator<Item = &'a ClaudeSession>,
) -> Vec<PathBuf> {
    let mut folders: Vec<PathBuf> = Vec::new();
    for session in sessions {
        if session.host.is_some() {
            continue;
        }
        let Some(folder) = session.path.as_ref().and_then(|path| path.parent()) else {
            continue;
        };
        let folder = match folder.to_str().and_then(|folder| {
            let (project, _) = folder.split_once("--claude-worktrees-")?;
            Some(PathBuf::from(project))
        }) {
            Some(project) => project,
            None => folder.to_path_buf(),
        };
        if !folders.contains(&folder) {
            folders.push(folder);
        }
    }
    folders
}

/// Where a session is, as its row says it.
fn session_place(project: &str, host: &Option<String>, several_machines: bool) -> SharedString {
    if several_machines {
        format!("{project} · {}", machine_name(host)).into()
    } else {
        project.to_string().into()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Group {
    Projects,
    Sessions,
    Messages,
}

impl Group {
    fn title(self) -> &'static str {
        match self {
            Group::Projects => "PROJECTS",
            Group::Sessions => "SESSIONS",
            Group::Messages => "IN MESSAGES",
        }
    }

    /// The group's name in the usage record.
    fn name(self) -> &'static str {
        match self {
            Group::Projects => "projects",
            Group::Sessions => "sessions",
            Group::Messages => "messages",
        }
    }
}

/// A row of the window. The numbers are places in the [`Catalog`]. A row
/// says nothing that changes while it shows, as how many sessions a group
/// found: the rows that stay are told from the ones that come.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Row {
    Header { group: Group },
    Project { project: usize },
    Session { session: usize, group: Group },
    /// Above the sessions a machine found after the group showed: the
    /// machine's name, the place of the label in the window's list of
    /// them. Without it the rows below read as older ones: a host that
    /// answered 23 ms after the others were shown had all its sessions
    /// under this machine's, with nothing saying so (review, 2026-11-22).
    Later { label: usize },
    /// The last row of the sessions found by their messages, when more
    /// than [`MESSAGES_SHOWN`] were found.
    ShowAll,
}

impl Row {
    fn group(self) -> Group {
        match self {
            Row::Header { group } | Row::Session { group, .. } => group,
            Row::Project { .. } => Group::Projects,
            Row::Later { .. } | Row::ShowAll => Group::Messages,
        }
    }

    fn can_select(self) -> bool {
        !matches!(self, Row::Header { .. } | Row::Later { .. })
    }
}

/// A line of a message with the text, cut around the match, and the places
/// of the text in it.
#[derive(Clone, Debug, PartialEq)]
struct Line {
    text: SharedString,
    matches: Vec<Range<usize>>,
}

/// The lines a session's row shows of its messages.
#[derive(Clone, Debug, Default, PartialEq)]
struct FoundLines {
    yours: Option<Line>,
    claudes: Option<Line>,
    /// The two cut for the room beside a title: a row of the sessions
    /// found by their titles keeps its height when a machine's answer
    /// brings its line, so that the rows under it stay where they are.
    yours_beside_title: Option<Line>,
    claudes_beside_title: Option<Line>,
    /// Your line as the machine found it, in lower case, to tell whether
    /// it says what the title says.
    yours_lowered: Option<String>,
}

impl FoundLines {
    fn of(found: &remote::MessageMatch, text: &str) -> Self {
        let line = |message: &Option<String>, lead_chars: usize| {
            message
                .as_ref()?
                .lines()
                .find_map(|line| line_around_match(line.trim(), text, lead_chars))
        };
        Self {
            yours: line(&found.yours, LINE_LEAD_CHARS),
            claudes: line(&found.claudes, LINE_LEAD_CHARS),
            yours_beside_title: line(&found.yours, BESIDE_TITLE_LEAD_CHARS),
            claudes_beside_title: line(&found.claudes, BESIDE_TITLE_LEAD_CHARS),
            yours_lowered: found
                .yours
                .as_ref()
                .map(|yours| yours.trim().to_lowercase())
                .filter(|yours| !yours.is_empty()),
        }
    }

    /// The line beside the title of a session found by its title too:
    /// yours, or Claude's when yours says what the title says, as the
    /// title of a session is most often its first message ("wallaby
    /// care" beside "wallaby care" in review on 2026-11-22).
    fn beside_title(&self, lowered_title: &str) -> Option<(&'static str, &Line)> {
        let title = lowered_title
            .strip_suffix(" (fork)")
            .unwrap_or(lowered_title);
        let repeats_title = self
            .yours_lowered
            .as_ref()
            .is_some_and(|yours| yours.contains(title) || title.contains(yours.as_str()));
        self.yours_beside_title
            .as_ref()
            .filter(|_| !repeats_title)
            .map(|line| ("You:", line))
            .or_else(|| {
                self.claudes_beside_title
                    .as_ref()
                    .map(|line| ("Claude:", line))
            })
    }
}

/// `line` cut so that the first place of `text`, in lower case, shows in
/// the window: from the line's beginning when the match is within
/// `lead_chars` of it, else from `lead_chars` before the match, after "…".
fn line_around_match(line: &str, text: &str, lead_chars: usize) -> Option<Line> {
    let matches = match_ranges(line, text);
    let first = matches.first()?;
    let before = line.get(..first.start)?;
    let start = if before.chars().count() <= lead_chars {
        0
    } else {
        before
            .char_indices()
            .rev()
            .nth(lead_chars.saturating_sub(1))
            .map_or(0, |(ix, _)| ix)
    };
    let end = line
        .get(start..)?
        .char_indices()
        .nth(LINE_CHARS)
        .map_or(line.len(), |(ix, _)| start + ix);
    let lead = if start == 0 { "" } else { "…" };
    let matches = matches
        .iter()
        .filter(|range| range.end <= end)
        .map(|range| range.start - start + lead.len()..range.end - start + lead.len())
        .collect();
    Some(Line {
        text: format!("{lead}{}", line.get(start..end)?).into(),
        matches,
    })
}

/// The sessions whose titles have `text`, the search text in lower case:
/// the running ones first, then by last use, [`MOST_TITLES`] at most.
fn sessions_by_title(catalog: &Catalog, text: &str) -> Vec<usize> {
    if text.is_empty() {
        return Vec::new();
    }
    let mut titles: Vec<(usize, &SessionCandidate)> = catalog
        .sessions
        .iter()
        .enumerate()
        .filter(|(_, candidate)| candidate.lowered_title.contains(text))
        .collect();
    titles.sort_by_key(|(_, candidate)| {
        (
            !candidate.running,
            std::cmp::Reverse(candidate.session.modified),
        )
    });
    titles.truncate(MOST_TITLES);
    titles.into_iter().map(|(session, _)| session).collect()
}

/// The sessions of `found`, the ones with the text in a message, to put
/// under the ones that show: those that aren't among the sessions found
/// by their titles nor among `shown`, newest first.
fn messages_to_add(
    catalog: &Catalog,
    found: &HashMap<String, FoundLines>,
    by_title: &[usize],
    shown: &[usize],
) -> Vec<usize> {
    let mut sessions: Vec<(usize, &SessionCandidate)> = catalog
        .sessions
        .iter()
        .enumerate()
        .filter(|(session, candidate)| {
            found.contains_key(&candidate.session.id)
                && !by_title.contains(session)
                && !shown.contains(session)
        })
        .collect();
    sessions.sort_by_key(|(_, candidate)| std::cmp::Reverse(candidate.session.modified));
    sessions.into_iter().map(|(session, _)| session).collect()
}

/// The rows for `text`, the search text in lower case: the projects whose
/// names have it, the name equal to it first, then the names that start
/// with it, each by last use; the sessions whose titles have it; and
/// `messages`, the sessions found by a message, in the order they came to
/// show, with a label above each of `later`, the places in them where the
/// sessions a machine found later begin. A group without rows has no
/// title, but for the messages when `messages_title` asks for it, as
/// while they are searched. Without a text: the projects used last.
fn rows_for(
    catalog: &Catalog,
    text: &str,
    messages: &[usize],
    later: &[usize],
    messages_title: bool,
    show_all: bool,
) -> Vec<Row> {
    let mut rows = Vec::new();
    let last_used = |project: &usize| {
        std::cmp::Reverse(
            catalog
                .projects
                .get(*project)
                .and_then(|project| project.last_used),
        )
    };
    let mut projects: Vec<usize> = (0..catalog.projects.len())
        .filter(|project| {
            catalog
                .projects
                .get(*project)
                .is_some_and(|project| project.lowered_name.contains(text))
        })
        .collect();
    projects.sort_by_key(|project| {
        let name = catalog
            .projects
            .get(*project)
            .map_or("", |project| project.lowered_name.as_str());
        let rank = if text.is_empty() || name == text {
            0
        } else if name.starts_with(text) {
            1
        } else {
            2
        };
        (rank, last_used(project))
    });
    projects.truncate(if text.is_empty() {
        RECENT_PROJECTS
    } else {
        MOST_PROJECTS
    });
    if !projects.is_empty() {
        rows.push(Row::Header {
            group: Group::Projects,
        });
        rows.extend(projects.into_iter().map(|project| Row::Project { project }));
    }
    if text.is_empty() {
        return rows;
    }

    let by_title = sessions_by_title(catalog, text);
    if !by_title.is_empty() {
        rows.push(Row::Header {
            group: Group::Sessions,
        });
        rows.extend(by_title.into_iter().map(|session| Row::Session {
            session,
            group: Group::Sessions,
        }));
    }

    if !messages.is_empty() || messages_title {
        rows.push(Row::Header {
            group: Group::Messages,
        });
    }
    let shown = if show_all || messages.len() <= MESSAGES_SHOWN {
        messages.len()
    } else {
        MESSAGES_SHOWN
    };
    for (place, session) in messages.iter().take(shown).enumerate() {
        if let Some(label) = later.iter().position(|later| *later == place) {
            rows.push(Row::Later { label });
        }
        rows.push(Row::Session {
            session: *session,
            group: Group::Messages,
        });
    }
    if shown < messages.len() {
        rows.push(Row::ShowAll);
    }
    rows
}

pub(crate) struct SearchWindow {
    sidebar: WeakEntity<ClaudeSidebar>,
    editor: Entity<Editor>,
    catalog: Catalog,
    /// The search text the rows are for.
    text: String,
    rows: Vec<Row>,
    /// The row Enter picks.
    selected: Option<usize>,
    list_state: ListState,
    /// The sessions with the text in a message, each with the lines its
    /// row shows, as far as the machines have answered.
    found: HashMap<String, FoundLines>,
    /// Those of them that show under "In messages", in the order they
    /// came to show: a row that shows never moves, and what a machine
    /// brings later goes below.
    messages: Vec<usize>,
    /// Where in them the sessions begin that a machine found after the
    /// group showed, each with the machine's name.
    later: Vec<(usize, SharedString)>,
    /// Whether the sessions found by their messages show yet, see
    /// [`MESSAGES_HELD_FOR`].
    messages_show: bool,
    /// The text is too long to search the messages for, see
    /// [`LONGEST_MESSAGE_QUERY`].
    messages_not_searched: bool,
    /// A machine couldn't write its index of the transcripts and read
    /// them for this search, which the group's title says.
    index_not_written: bool,
    show_messages: Option<Task<()>>,
    /// A search of the transcripts for each machine that hasn't answered
    /// yet; a search the next key replaced ends with its task.
    searches: Vec<Task<()>>,
    pending_searches: usize,
    show_all: bool,
    /// Where the pointer was last seen. A row under a pointer that rests
    /// isn't selected as the rows change under it, so that Enter picks the
    /// first row.
    pointer: Point<Pixels>,
    opened_at: Instant,
    picked: bool,
    _subscriptions: Vec<Subscription>,
}

impl SearchWindow {
    pub fn new(
        sidebar: WeakEntity<ClaudeSidebar>,
        catalog: Catalog,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let editor = cx.new(|cx| {
            let mut editor = Editor::single_line(window, cx);
            editor.set_placeholder_text("Search", window, cx);
            editor
        });
        // An edit, and an input method's word that counts as confirmed
        // without one, as for the sidebar's own box.
        let subscriptions = vec![cx.observe(&editor, |this, _, cx| this.text_changed(cx))];
        let mut this = Self {
            sidebar,
            editor,
            catalog,
            text: String::new(),
            rows: Vec::new(),
            selected: None,
            list_state: ListState::new(0, gpui::ListAlignment::Top, px(1000.)),
            found: HashMap::default(),
            messages: Vec::new(),
            later: Vec::new(),
            messages_show: false,
            messages_not_searched: false,
            index_not_written: false,
            show_messages: None,
            searches: Vec::new(),
            pending_searches: 0,
            show_all: false,
            pointer: window.mouse_position(),
            opened_at: Instant::now(),
            picked: false,
            _subscriptions: subscriptions,
        };
        this.show_rows(true, cx);
        this
    }

    /// Works the rows out again. The selection goes to the first row for a
    /// new text, and else stays on its row.
    fn show_rows(&mut self, new_text: bool, cx: &mut Context<Self>) {
        let later: Vec<usize> = self.later.iter().map(|(place, _)| *place).collect();
        let rows = rows_for(
            &self.catalog,
            &self.text,
            &self.messages,
            &later,
            self.pending_searches > 0 || self.messages_not_searched || self.index_not_written,
            self.show_all,
        );
        let first = rows.iter().position(|row| row.can_select());
        let selected = if new_text {
            first
        } else {
            self.selected
                .and_then(|selected| {
                    let row = self.rows.get(selected)?;
                    rows.iter()
                        .position(|new| new == row)
                        .or_else(|| rows.get(selected)?.can_select().then_some(selected))
                })
                .or(first)
        };
        if new_text {
            self.list_state.reset(rows.len());
        } else {
            // Rows come and go at the end: the ones that stay keep their
            // heights and the list its place.
            let stay = self
                .rows
                .iter()
                .zip(&rows)
                .take_while(|(old, new)| old == new)
                .count();
            self.list_state
                .splice(stay..self.rows.len(), rows.len() - stay);
        }
        self.rows = rows;
        self.selected = selected;
        cx.notify();
    }

    fn text_changed(&mut self, cx: &mut Context<Self>) {
        let text = ClaudeSidebar::search_text_of(&self.editor, cx);
        if text == self.text {
            return;
        }
        self.text = text;
        self.show_all = false;
        self.search_messages(cx);
        self.show_rows(true, cx);
        let shown = |group: Group| {
            self.rows
                .iter()
                .filter(|row| row.can_select() && row.group() == group)
                .count()
        };
        usage::action(
            "search-in-window",
            Via::Key,
            serde_json::json!({
                "text": self.text,
                "projects_shown": shown(Group::Projects),
                "sessions_shown": shown(Group::Sessions),
                "searches_messages": self.pending_searches > 0,
            }),
        );
    }

    /// Searches the transcripts for the text once the typing stopped: on
    /// this machine and on each SSH host the sidebar's own search reads.
    fn search_messages(&mut self, cx: &mut Context<Self>) {
        self.found.clear();
        self.messages.clear();
        self.later.clear();
        self.messages_show = false;
        self.messages_not_searched = false;
        self.index_not_written = false;
        self.show_messages = None;
        self.searches.clear();
        self.pending_searches = 0;
        let length = self.text.chars().count();
        if length < 2 {
            return;
        }
        if length > LONGEST_MESSAGE_QUERY {
            self.messages_not_searched = true;
            return;
        }
        let Some(sidebar) = self.sidebar.upgrade() else {
            return;
        };
        let started = Instant::now();
        for (workspace, host, roots) in sidebar.read(cx).hosts_to_search(cx) {
            let text = self.text.clone();
            self.searches.push(cx.spawn(async move |this, cx| {
                cx.background_executor().timer(MESSAGE_SEARCH_DELAY).await;
                let found =
                    remote::search_messages(&workspace, &roots, &text, remote::REPLIES_READ, cx)
                        .await
                        .log_err()
                        .unwrap_or_default();
                this.update(cx, |this, cx| {
                    this.messages_found(&text, Some(host), found, started, cx)
                })
                .ok();
            }));
        }
        let folders = self.catalog.local_folders();
        if !folders.is_empty() {
            let text = self.text.clone();
            self.searches.push(cx.spawn(async move |this, cx| {
                cx.background_executor().timer(MESSAGE_SEARCH_DELAY).await;
                let found = remote::search_local_messages(
                    folders,
                    Some(text.clone()),
                    cx.background_executor().clone(),
                )
                .await
                .log_err()
                .unwrap_or_default();
                this.update(cx, |this, cx| {
                    this.messages_found(&text, None, found, started, cx)
                })
                .ok();
            }));
        }
        self.pending_searches = self.searches.len();
        if self.pending_searches > 0 {
            self.show_messages = Some(cx.spawn(async move |this, cx| {
                cx.background_executor().timer(MESSAGES_HELD_FOR).await;
                this.update(cx, |this, cx| {
                    this.messages_show = true;
                    this.add_messages(None, cx);
                })
                .ok();
            }));
        }
    }

    /// Puts the sessions the machines found since under the ones that
    /// show, newest first among themselves; under a label with the name
    /// of `later_from`, the machine that brings them after the group
    /// showed.
    fn add_messages(&mut self, later_from: Option<SharedString>, cx: &mut Context<Self>) {
        if self.messages_show {
            let by_title = sessions_by_title(&self.catalog, &self.text);
            let new = messages_to_add(&self.catalog, &self.found, &by_title, &self.messages);
            if let Some(machine) = later_from
                && !new.is_empty()
                && !self.messages.is_empty()
            {
                self.later.push((self.messages.len(), machine));
            }
            self.messages.extend(new);
        }
        self.show_rows(false, cx);
    }

    /// A machine answered: `found` are its sessions with `text` in a
    /// message. An answer for a text the next key replaced shows nothing.
    pub(crate) fn messages_found(
        &mut self,
        text: &str,
        host: Option<String>,
        answer: remote::SearchAnswer,
        started: Instant,
        cx: &mut Context<Self>,
    ) {
        if text != self.text {
            return;
        }
        self.pending_searches = self.pending_searches.saturating_sub(1);
        let found = answer.matches;
        self.index_not_written |= answer.index_error.is_some();
        let sessions_found = found.len();
        for (id, found) in &found {
            // A session keeps the lines it has: its row may show.
            self.found
                .entry(id.clone())
                .or_insert_with(|| FoundLines::of(found, text));
        }
        let later_from = self
            .messages_show
            .then(|| SharedString::from(machine_name(&host).to_string()));
        if self.pending_searches == 0 {
            self.messages_show = true;
            self.show_messages = None;
        }
        self.add_messages(later_from, cx);
        usage::event(
            "search-window-messages",
            serde_json::json!({
                "text": self.text,
                "host": host,
                "sessions_found": sessions_found,
                "in_messages": self.messages.len(),
                "still_searching": self.pending_searches,
                "index_error": answer.index_error,
                "after_ms": u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
            }),
        );
    }

    fn select(&mut self, ix: usize, cx: &mut Context<Self>) {
        if self.selected != Some(ix) && self.rows.get(ix).is_some_and(|row| row.can_select()) {
            self.selected = Some(ix);
            // The first row shows with its group's title, and the last one
            // by the list's end: the list knows the height of a row only
            // once it drew it, so a row far down can't be told where it is.
            if self.rows.iter().position(|row| row.can_select()) == Some(ix) {
                self.list_state.scroll_to(ListOffset::default());
            } else if ix + 1 == self.rows.len() {
                self.list_state.scroll_to_end();
            } else {
                self.list_state.scroll_to_reveal_item(ix);
            }
            cx.notify();
        }
    }

    /// The next row to stop on from the selected one, `forward` or back,
    /// past the groups' titles and around the ends, as in the file finder.
    fn step(&mut self, forward: bool, cx: &mut Context<Self>) {
        let count = self.rows.len();
        let Some(selected) = self.selected else {
            return;
        };
        let next = (1..=count)
            .map(|step| {
                if forward {
                    (selected + step) % count
                } else {
                    (selected + count - step % count) % count
                }
            })
            .find(|ix| self.rows.get(*ix).is_some_and(|row| row.can_select()));
        if let Some(next) = next {
            self.select(next, cx);
        }
    }

    fn select_next(&mut self, _: &menu::SelectNext, _: &mut Window, cx: &mut Context<Self>) {
        self.step(true, cx);
    }

    fn select_previous(
        &mut self,
        _: &menu::SelectPrevious,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.step(false, cx);
    }

    fn select_first(&mut self, _: &menu::SelectFirst, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(first) = self.rows.iter().position(|row| row.can_select()) {
            self.select(first, cx);
        }
    }

    fn select_last(&mut self, _: &menu::SelectLast, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(last) = self.rows.iter().rposition(|row| row.can_select()) {
            self.select(last, cx);
        }
    }

    fn confirm(&mut self, _: &menu::Confirm, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(selected) = self.selected {
            self.pick(selected, Via::Key, window, cx);
        }
    }

    fn cancel(&mut self, _: &menu::Cancel, _: &mut Window, cx: &mut Context<Self>) {
        cx.emit(DismissEvent);
    }

    /// Starts a session in the row's project as its "+" does, or opens the
    /// row's session as a click on its row in the list does, once the
    /// window is gone and the keys are back where they were.
    fn pick(&mut self, ix: usize, via: Via, window: &mut Window, cx: &mut Context<Self>) {
        let Some(row) = self.rows.get(ix).copied() else {
            return;
        };
        let place = self
            .rows
            .iter()
            .take(ix + 1)
            .filter(|row| row.can_select())
            .count();
        let place_in_group = self
            .rows
            .iter()
            .take(ix + 1)
            .filter(|other| other.can_select() && other.group() == row.group())
            .count();
        let mut fields = serde_json::json!({
            "text": self.text,
            "group": row.group().name(),
            "place": place,
            "place_in_group": place_in_group,
        });
        let sidebar = self.sidebar.clone();
        match row {
            Row::Header { .. } | Row::Later { .. } => {}
            Row::ShowAll => {
                fields["found"] = self.messages.len().into();
                usage::action("show-all-in-search-window", via, fields);
                self.show_all = true;
                self.show_rows(false, cx);
                // The first of the rows that came takes the row's place and
                // the highlight, and shows at the list's top, with the
                // others under it: for some hours of 2026-11-22 the list
                // went back to its beginning here, with the highlight out
                // of sight. The list doesn't know the heights of the rows
                // that came yet, so it can't be told to show one whole.
                self.selected = Some(ix);
                self.list_state.scroll_to(ListOffset {
                    item_ix: ix,
                    offset_in_item: px(0.),
                });
            }
            Row::Project { project } => {
                let Some(project) = self.catalog.projects.get(project) else {
                    return;
                };
                fields["picked"] = "project".into();
                fields["folder"] = project.cwd.display().to_string().into();
                fields["host"] = project.host.clone().into();
                usage::action("pick-in-search-window", via, fields);
                self.picked = true;
                cx.emit(DismissEvent);
                let (cwd, host) = (project.cwd.clone(), project.host.clone());
                window.defer(cx, move |window, cx| {
                    sidebar
                        .update(cx, |sidebar, cx| {
                            sidebar.start_new_session(
                                claude_sessions::Agent::Claude,
                                cwd,
                                host,
                                window,
                                cx,
                            )
                        })
                        .log_err();
                });
            }
            Row::Session { session, .. } => {
                let Some(candidate) = self.catalog.sessions.get(session) else {
                    return;
                };
                let session = candidate.session.clone();
                let about_session = sidebar
                    .read_with(cx, |sidebar, cx| sidebar.usage_session(&session.id, cx))
                    .log_err();
                if let (Some(fields), Some(serde_json::Value::Object(about_session))) =
                    (fields.as_object_mut(), about_session)
                {
                    fields.insert("picked".into(), "session".into());
                    fields.extend(about_session);
                }
                usage::action("pick-in-search-window", via, fields);
                self.picked = true;
                cx.emit(DismissEvent);
                window.defer(cx, move |window, cx| {
                    sidebar
                        .update(cx, |sidebar, cx| {
                            sidebar.opens_by_row = true;
                            sidebar.open_session(session, window, cx);
                            sidebar.opens_by_row = false;
                        })
                        .log_err();
                });
            }
        }
    }

    fn render_row(&mut self, ix: usize, cx: &mut Context<Self>) -> AnyElement {
        let Some(row) = self.rows.get(ix).copied() else {
            return div().into_any_element();
        };
        let selected = self.selected == Some(ix);
        let small_muted = |text: SharedString| {
            Label::new(text)
                .size(LabelSize::Small)
                .color(Color::Muted)
                .truncate()
        };
        let at_the_right = |text: SharedString| {
            div().flex_none().child(
                Label::new(text)
                    .size(LabelSize::XSmall)
                    .color(Color::Muted),
            )
        };
        // `HighlightedLabel` ignores its own weight, so the title takes it
        // from here.
        let title = |text: SharedString| {
            let matches = match_ranges(&text, &self.text);
            div()
                .min_w_0()
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .child(HighlightedLabel::from_ranges(text, matches).truncate())
        };
        let line = |who: &'static str, line: &Line| {
            h_flex()
                .min_w_0()
                .gap_1()
                .child(
                    div().flex_none().child(
                        Label::new(who)
                            .size(LabelSize::Small)
                            .color(Color::Placeholder),
                    ),
                )
                .child(
                    div().flex_1().min_w_0().child(
                        HighlightedLabel::from_ranges(line.text.clone(), line.matches.clone())
                            .size(LabelSize::Small)
                            .color(Color::Muted)
                            .truncate(),
                    ),
                )
        };
        let content = match row {
            Row::Header { group } => {
                let searching = group == Group::Messages && self.pending_searches > 0;
                let found = match (group, self.messages.len()) {
                    (Group::Messages, 1) => Some("1 session".to_string()),
                    (Group::Messages, found) if found > 0 => Some(format!("{found} sessions")),
                    _ => None,
                };
                let note = match (found, searching) {
                    _ if group == Group::Messages && self.messages_not_searched => Some(format!(
                        "not searched: more than {LONGEST_MESSAGE_QUERY} characters"
                    )),
                    (Some(found), true) => Some(format!("{found} · searching…")),
                    (Some(found), false) => Some(found),
                    (None, true) => Some("searching…".to_string()),
                    (None, false) => None,
                };
                // The answer is whole, and slow each time: the transcripts
                // were read for it.
                let note = if group == Group::Messages && self.index_not_written {
                    let said = "the search's index could not be written";
                    Some(note.map_or(said.to_string(), |note| format!("{note} · {said}")))
                } else {
                    note
                };
                return h_flex()
                    .debug_selector(move || format!("claude-search-row-{ix}"))
                    .w_full()
                    .px_3()
                    .pt_2()
                    .pb_0p5()
                    .justify_between()
                    .child(
                        Label::new(group.title())
                            .size(LabelSize::XSmall)
                            .color(Color::Muted),
                    )
                    .when_some(note, |header, note| header.child(at_the_right(note.into())))
                    .into_any_element();
            }
            Row::Later { label } => {
                let machine = self
                    .later
                    .get(label)
                    .map(|(_, machine)| machine.clone())
                    .unwrap_or_default();
                return div()
                    .debug_selector(move || format!("claude-search-row-{ix}"))
                    .w_full()
                    .px_3()
                    .pt_1p5()
                    .pb_0p5()
                    .child(
                        Label::new(format!("{machine} · answered later"))
                            .size(LabelSize::XSmall)
                            .color(Color::Muted),
                    )
                    .into_any_element();
            }
            Row::ShowAll => div()
                .child(
                    Label::new(format!("Show all {}", self.messages.len()))
                        .size(LabelSize::Small)
                        .color(Color::Accent),
                )
                .into_any_element(),
            Row::Project { project } => {
                let Some(project) = self.catalog.projects.get(project) else {
                    return div().into_any_element();
                };
                h_flex()
                    .gap_2p5()
                    .child(title(project.name.clone()).flex_none().max_w_1_2())
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(small_muted(project.place.clone())),
                    )
                    .when(selected, |row| {
                        row.child(at_the_right("↵ new session".into()))
                    })
                    .into_any_element()
            }
            Row::Session { session, group } => {
                let Some(candidate) = self.catalog.sessions.get(session) else {
                    return div().into_any_element();
                };
                let place = &candidate.place;
                let lines = self.found.get(&candidate.session.id);
                match group {
                    Group::Messages => {
                        let day = chrono::DateTime::<chrono::Local>::from(
                            candidate.session.modified,
                        )
                        .format("%b %-d");
                        v_flex()
                            .child(
                                h_flex()
                                    .gap_2p5()
                                    .child(title(candidate.title.clone()).flex_1())
                                    .child(at_the_right(format!("{place} · {day}").into())),
                            )
                            .when_some(
                                lines.and_then(|lines| lines.yours.as_ref()),
                                |row, yours| row.child(line("You:", yours)),
                            )
                            .when_some(
                                lines.and_then(|lines| lines.claudes.as_ref()),
                                |row, claudes| row.child(line("Claude:", claudes)),
                            )
                            .into_any_element()
                    }
                    // One line, whose height a machine's answer leaves as
                    // it is: the session's line comes beside the title.
                    _ => {
                        let status = if candidate.running {
                            "running"
                        } else {
                            "stopped"
                        };
                        let beside_title =
                            lines.and_then(|lines| lines.beside_title(&candidate.lowered_title));
                        // A long title starts shortly before its match.
                        let title = line_around_match(
                            &candidate.title,
                            &self.text,
                            TITLE_LEAD_CHARS,
                        )
                        .map(|title| {
                            div()
                                .min_w_0()
                                .flex_shrink_1()
                                .max_w(relative(0.45))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .child(
                                    HighlightedLabel::from_ranges(title.text, title.matches)
                                        .truncate(),
                                )
                        });
                        h_flex()
                            .gap_2p5()
                            .children(title)
                            // The place gives way to the line, whose match
                            // is what the row is there for.
                            .child(
                                div()
                                    .min_w_0()
                                    .flex_shrink_1()
                                    .child(small_muted(format!("{place} · {status}").into())),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .when(beside_title.is_some(), |beside| {
                                        beside.min_w(rems_from_px(170_f32))
                                    })
                                    .when(beside_title.is_none(), |beside| beside.min_w_0())
                                    .when_some(beside_title, |beside, (who, found)| {
                                        beside.child(line(who, found))
                                    }),
                            )
                            .child(at_the_right(
                                relative_time(candidate.session.modified).into(),
                            ))
                            .into_any_element()
                    }
                }
            }
        };
        let selected_bg = cx.theme().colors().element_selected;
        div()
            .id(("claude-search-row", ix))
            .debug_selector(move || format!("claude-search-row-{ix}"))
            .px_3()
            .py_1()
            .cursor_pointer()
            .when(selected, |row| row.bg(selected_bg))
            .child(content)
            .on_mouse_move(cx.listener(move |this, event: &MouseMoveEvent, _, cx| {
                if this.pointer != event.position {
                    this.pointer = event.position;
                    this.select(ix, cx);
                }
            }))
            .on_click(cx.listener(move |this, _, window, cx| {
                this.pick(ix, Via::Pointer, window, cx);
            }))
            .into_any_element()
    }

    #[cfg(test)]
    pub fn set_text(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.editor
            .update(cx, |editor, cx| editor.set_text(text, window, cx));
    }

    /// The rows as short words, for the tests: the selected one starts
    /// with ">", and a session's lines follow its title.
    #[cfg(test)]
    pub fn shown(&self) -> Vec<String> {
        self.rows
            .iter()
            .enumerate()
            .map(|(ix, row)| {
                let mark = if self.selected == Some(ix) { ">" } else { "" };
                match row {
                    Row::Header { group } => {
                        let searching = *group == Group::Messages && self.pending_searches > 0;
                        format!(
                            "{}{}{}{}",
                            group.title(),
                            if *group == Group::Messages && !self.messages.is_empty() {
                                format!(" {}", self.messages.len())
                            } else {
                                String::new()
                            },
                            if searching { " searching" } else { "" },
                            if *group == Group::Messages && self.messages_not_searched {
                                " not searched"
                            } else if *group == Group::Messages && self.index_not_written {
                                " index not written"
                            } else {
                                ""
                            }
                        )
                    }
                    Row::Project { project } => {
                        format!("{mark}project {}", self.catalog.projects[*project].place)
                    }
                    Row::Session { session, group } => {
                        let candidate = &self.catalog.sessions[*session];
                        let lines = self.found.get(&candidate.session.id);
                        let line = |who: &str, line: Option<&Line>| {
                            line.map(|line| format!(" | {who} {}", line.text))
                                .unwrap_or_default()
                        };
                        let lines = match (group, lines) {
                            (Group::Messages, Some(lines)) => format!(
                                "{}{}",
                                line("You:", lines.yours.as_ref()),
                                line("Claude:", lines.claudes.as_ref())
                            ),
                            (_, Some(lines)) => lines
                                .beside_title(&candidate.lowered_title)
                                .map(|(who, found)| line(who, Some(found)))
                                .unwrap_or_default(),
                            (_, None) => String::new(),
                        };
                        format!("{mark}session {}{lines}", candidate.title)
                    }
                    Row::Later { label } => format!(
                        "LATER {}",
                        self.later
                            .get(*label)
                            .map(|(_, machine)| machine.as_ref())
                            .unwrap_or_default()
                    ),
                    Row::ShowAll => format!("{mark}show all {}", self.messages.len()),
                }
            })
            .collect()
    }

    /// The titles of the sessions the window has as running.
    #[cfg(test)]
    pub fn running(&self) -> Vec<String> {
        self.catalog
            .sessions
            .iter()
            .filter(|candidate| candidate.running)
            .map(|candidate| candidate.title.to_string())
            .collect()
    }

    /// Where each session's row says the session is.
    #[cfg(test)]
    pub fn places(&self) -> Vec<String> {
        self.catalog
            .sessions
            .iter()
            .map(|candidate| format!("{}: {}", candidate.title, candidate.place))
            .collect()
    }
}

impl ModalView for SearchWindow {
    fn on_before_dismiss(&mut self, _: &mut Window, _: &mut Context<Self>) -> DismissDecision {
        if !self.picked {
            // Once: the window can be asked again as it goes.
            self.picked = true;
            usage::event(
                "search-window-closed",
                serde_json::json!({
                    "text": self.text,
                    "open_ms": u64::try_from(self.opened_at.elapsed().as_millis())
                        .unwrap_or(u64::MAX),
                }),
            );
        }
        DismissDecision::Dismiss(true)
    }

    fn fade_out_background(&self) -> bool {
        true
    }
}

impl EventEmitter<DismissEvent> for SearchWindow {}

impl Focusable for SearchWindow {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.editor.focus_handle(cx)
    }
}

impl Render for SearchWindow {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let border = cx.theme().colors().border_variant;
        let nothing_found =
            self.rows.is_empty() && self.pending_searches == 0 && !self.text.is_empty();
        v_flex()
            .debug_selector(|| "claude-search-window".into())
            // The file finder's keys: Up, Down, Enter and Escape.
            .key_context("Picker")
            .w(rems_from_px(660_f32))
            .elevation_3(cx)
            .overflow_hidden()
            .on_action(cx.listener(Self::select_next))
            .on_action(cx.listener(Self::select_previous))
            .on_action(cx.listener(Self::select_first))
            .on_action(cx.listener(Self::select_last))
            .on_action(cx.listener(Self::confirm))
            .on_action(cx.listener(Self::cancel))
            .child(
                h_flex()
                    .px_3()
                    .py_2()
                    .gap_2()
                    .border_b_1()
                    .border_color(border)
                    .child(div().flex_1().min_w_0().child(self.editor.clone()))
                    .child(
                        Label::new("projects, sessions, messages")
                            .size(LabelSize::XSmall)
                            .color(Color::Muted),
                    ),
            )
            .when(nothing_found, |window| {
                window.child(
                    div().px_3().py_2().child(
                        Label::new("No projects or sessions match")
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    ),
                )
            })
            .when(!self.rows.is_empty(), |window| {
                // The panel ends under its bottom row for a few rows and
                // for a hundred: with the limit on the list itself the
                // panel went on to the window's bottom once the rows
                // didn't fit (found in review on 2026-11-22).
                window.child(
                    v_flex()
                        .debug_selector(|| "claude-search-rows".into())
                        .max_h(rems_from_px(480_f32))
                        .when(self.pending_searches > 0 && !self.messages_show, |rows| {
                            rows.min_h(rems_from_px(WAITING_ROWS_HEIGHT))
                        })
                        .overflow_hidden()
                        .child(
                            list(
                                self.list_state.clone(),
                                cx.processor(|this, ix, _, cx| this.render_row(ix, cx)),
                            )
                            .with_sizing_behavior(ListSizingBehavior::Infer)
                            .flex_grow_1()
                            .pb_1(),
                        ),
                )
            })
            .child(
                h_flex()
                    .debug_selector(|| "claude-search-footer".into())
                    .px_3()
                    .py_1()
                    .gap_4()
                    .border_t_1()
                    .border_color(border)
                    .children(["↑ ↓ move", "↵ open", "esc close"].map(|hint| {
                        Label::new(hint)
                            .size(LabelSize::XSmall)
                            .color(Color::Muted)
                    })),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use claude_sessions::SessionStats;

    fn project(name: &str, used_secs: Option<u64>) -> ProjectCandidate {
        ProjectCandidate::new(
            &PathBuf::from(format!("/work/{name}")),
            &Some("devbox".to_string()),
            name.to_string().into(),
            used_secs.map(|secs| SystemTime::UNIX_EPOCH + Duration::from_secs(secs)),
        )
    }

    fn session(id: &str, title: &str, running: bool, used_secs: u64) -> SessionCandidate {
        SessionCandidate {
            session: ClaudeSession {
                id: id.into(),
                cwd: PathBuf::from("/work/app"),
                title: title.into(),
                created: SystemTime::UNIX_EPOCH,
                modified: SystemTime::UNIX_EPOCH + Duration::from_secs(used_secs),
                git_branch: None,
                forked: false,
                forked_from: None,
                stats: SessionStats::default(),
                path: None,
                host: Some("devbox".to_string()),
                agent: claude_sessions::Agent::Claude,
            },
            title: title.to_string().into(),
            lowered_title: title.to_lowercase(),
            place: "app".into(),
            running,
        }
    }

    /// The rows as short words: a group's title, a project's name, a
    /// session's id.
    fn words(catalog: &Catalog, rows: &[Row]) -> Vec<String> {
        rows.iter()
            .map(|row| match row {
                Row::Header { group } => group.title().to_string(),
                Row::Project { project } => catalog.projects[*project].name.to_string(),
                Row::Session { session, .. } => catalog.sessions[*session].session.id.clone(),
                Row::Later { label } => format!("later {label}"),
                Row::ShowAll => "show all".to_string(),
            })
            .collect()
    }

    fn found_in(ids: &[&str]) -> HashMap<String, FoundLines> {
        ids.iter()
            .map(|id| (id.to_string(), FoundLines::default()))
            .collect()
    }

    /// As on 2026-11-22: "tmp" listed 177 sessions with the word in a
    /// message, and the project named tmp, in which the user wanted a new
    /// session, was a header somewhere among them. The project whose name
    /// is the text comes first, then the names that start with it, then
    /// the others, each by last use, five at most.
    #[test]
    fn test_projects_come_first_by_how_their_names_match() {
        let catalog = Catalog {
            projects: vec![
                project("my-tmp", Some(900)),
                project("tmp-old", Some(100)),
                project("TMP", Some(50)),
                project("tmp-new", Some(800)),
                project("house", Some(1000)),
                project("attempt-tmp", Some(700)),
                project("tmpfs", None),
                project("x-tmp-y", Some(10)),
            ],
            sessions: Vec::new(),
        };
        let rows = rows_for(&catalog, "tmp", &[], &[], false, false);
        assert_eq!(
            words(&catalog, &rows),
            ["PROJECTS", "TMP", "tmp-new", "tmp-old", "tmpfs", "my-tmp"]
        );
        // Before you type: the projects used last, eight at most, and no
        // session.
        let mut catalog = catalog;
        catalog.projects.push(project("ninth", Some(5)));
        catalog.sessions.push(session("s1", "a title", true, 1));
        let rows = rows_for(&catalog, "", &[0], &[], false, false);
        assert_eq!(
            words(&catalog, &rows),
            [
                "PROJECTS",
                "house",
                "my-tmp",
                "tmp-new",
                "attempt-tmp",
                "tmp-old",
                "TMP",
                "x-tmp-y",
                "ninth"
            ]
        );
        assert!(rows_for(&catalog, "zzz", &[], &[], false, false).is_empty());
    }

    /// Sessions by title: the running ones first, then by last use, eight
    /// at most. Sessions by a message: the others, newest first, each
    /// session once, twenty before "Show all".
    #[test]
    fn test_sessions_by_title_then_by_message_each_once() {
        let mut catalog = Catalog::default();
        // Ten titles with the word: two of them run.
        for index in 0..10u64 {
            catalog.sessions.push(session(
                &format!("title-{index}"),
                &format!("Plane tickets {index}"),
                index == 3 || index == 7,
                index,
            ));
        }
        // Thirty more found by a message alone.
        for index in 0..30u64 {
            catalog.sessions.push(session(
                &format!("message-{index:02}"),
                "something else",
                index == 0,
                100 + index,
            ));
        }
        let mut ids: Vec<String> = (0..30).map(|index| format!("message-{index:02}")).collect();
        // A message of a session found by its title has the word too, and
        // so has one of a session the title group has no room for.
        ids.push("title-9".to_string());
        ids.push("title-0".to_string());
        // A session the sidebar doesn't list, as a hidden one.
        ids.push("not-listed".to_string());
        let ids: Vec<&str> = ids.iter().map(String::as_str).collect();
        let found = found_in(&ids);

        let by_title = sessions_by_title(&catalog, "plane");
        let messages = messages_to_add(&catalog, &found, &by_title, &[]);
        assert_eq!(messages.len(), 31);
        let rows = rows_for(&catalog, "plane", &messages, &[], false, false);
        let shown = words(&catalog, &rows);
        assert_eq!(
            shown[..10],
            [
                "SESSIONS", "title-7", "title-3", "title-9", "title-8", "title-6", "title-5",
                "title-4", "title-2", "IN MESSAGES"
            ]
        );
        assert_eq!(shown[10], "message-29");
        assert_eq!(shown[29], "message-10");
        assert_eq!(shown[30], "show all");
        assert_eq!(shown.len(), 31);
        assert_eq!(
            shown.iter().filter(|row| *row == "title-9").count(),
            1,
            "a session shows once"
        );

        let rows = rows_for(&catalog, "plane", &messages, &[], false, true);
        let shown = words(&catalog, &rows);
        assert_eq!(shown.len(), 41);
        assert_eq!(shown[39], "message-00");
        assert_eq!(shown[40], "title-0", "the oldest, by its message");

        // While the machines are searched the group has its title, also
        // with nothing found yet.
        let rows = rows_for(&catalog, "plane", &[], &[], true, false);
        assert_eq!(words(&catalog, &rows).last().map(String::as_str), Some("IN MESSAGES"));
        let rows = rows_for(&catalog, "plane", &[], &[], false, false);
        assert_eq!(words(&catalog, &rows).len(), 9);
    }

    /// What a machine brings later goes under the rows that show, newest
    /// first among themselves, and no row that shows moves: as on
    /// 2026-11-22, when the sessions of an SSH host that answered a second
    /// after this machine came in between this machine's by their dates,
    /// and a click on the first row's place opened another session than a
    /// moment before.
    #[test]
    fn test_sessions_a_machine_finds_later_go_below_the_ones_that_show() {
        let mut catalog = Catalog::default();
        for index in 0..6u64 {
            catalog.sessions.push(session(
                &format!("here-{index}"),
                "something",
                false,
                100 + 10 * index,
            ));
            catalog.sessions.push(session(
                &format!("host-{index}"),
                "something",
                false,
                105 + 10 * index,
            ));
        }
        let here = found_in(&["here-0", "here-1", "here-2", "here-3", "here-4", "here-5"]);
        let mut messages = messages_to_add(&catalog, &here, &[], &[]);
        let first = words(&catalog, &rows_for(&catalog, "numbat", &messages, &[], true, false));
        assert_eq!(
            first,
            ["IN MESSAGES", "here-5", "here-4", "here-3", "here-2", "here-1", "here-0"]
        );
        let mut both = here;
        both.extend(found_in(&["host-1", "host-5", "host-3"]));
        let later = messages_to_add(&catalog, &both, &[], &messages);
        messages.extend(later);
        // A label with the machine's name comes above them.
        let second = words(&catalog, &rows_for(&catalog, "numbat", &messages, &[6], false, false));
        assert_eq!(second[..first.len()], first[..], "the rows that showed stay");
        assert_eq!(second[first.len()..], ["later 0", "host-5", "host-3", "host-1"]);
        assert!(messages_to_add(&catalog, &both, &[], &messages).is_empty());
    }

    /// A line shows its match: from the line's start when the match is
    /// near it, else from forty characters before the match, and no more
    /// than two hundred characters.
    #[test]
    fn test_a_line_is_cut_around_its_match() {
        let lead = LINE_LEAD_CHARS;
        let line =
            line_around_match("what if we hit the Rate Limit in a run", "rate limit", lead).unwrap();
        assert_eq!(&*line.text, "what if we hit the Rate Limit in a run");
        assert_eq!(line.matches, [19..29]);

        let long = format!("{} the rate limit {}", "a".repeat(100), "b".repeat(400));
        let line = line_around_match(&long, "rate limit", lead).unwrap();
        assert!(line.text.starts_with("…"));
        let (start, end) = (line.matches[0].start, line.matches[0].end);
        assert_eq!(&line.text[start..end], "rate limit");
        assert_eq!(line.text[..start].chars().count(), 1 + LINE_LEAD_CHARS);
        assert_eq!(line.text.chars().count(), 1 + LINE_CHARS);

        // Letters of several bytes are cut between letters.
        let wide = format!("{}限流了 {}", "前".repeat(60), "后".repeat(300));
        let line = line_around_match(&wide, "限流", lead).unwrap();
        assert_eq!(&line.text[line.matches[0].clone()], "限流");
        assert_eq!(line.text.chars().count(), 1 + LINE_CHARS);

        assert_eq!(line_around_match("nothing here", "rate limit", lead), None);

        // A long title whose match is far in: the row has half the panel
        // for it, and a title cut there showed no match.
        let title = "an investigation into the feeding and the care of a wallaby in winter";
        let line = line_around_match(title, "wallaby", TITLE_LEAD_CHARS).unwrap();
        assert_eq!(&*line.text, "…d the care of a wallaby in winter");
        assert_eq!(&line.text[line.matches[0].clone()], "wallaby");
    }

    /// A row shows up to two lines: the first line of your message that
    /// has the text and the first of Claude's. A message of yours whose
    /// record was too long to read has no line. Beside a title there is
    /// room for one, yours before Claude's, cut nearer to its match.
    #[test]
    fn test_the_lines_of_a_session_found_by_its_messages() {
        let lines = FoundLines::of(
            &remote::MessageMatch {
                yours: Some(
                    "first line\n  then, after some words of the question, the Numbat\nand a numbat again"
                        .to_string(),
                ),
                claudes: Some("Sure.\n\nThe numbat eats termites.".to_string()),
            },
            "numbat",
        );
        assert_eq!(
            lines.yours.as_ref().map(|line| line.text.to_string()),
            Some("…, after some words of the question, the Numbat".to_string())
        );
        assert_eq!(
            lines.claudes.as_ref().map(|line| line.text.to_string()),
            Some("The numbat eats termites.".to_string())
        );
        let beside_title = |lines: &FoundLines, title: &str| {
            lines
                .beside_title(title)
                .map(|(who, line)| format!("{who} {}", line.text))
        };
        assert_eq!(
            beside_title(&lines, "about animals"),
            Some("You: …, the Numbat".to_string())
        );
        let lines = FoundLines::of(
            &remote::MessageMatch {
                yours: Some(String::new()),
                claudes: Some("A numbat.".to_string()),
            },
            "numbat",
        );
        assert_eq!(lines.yours, None);
        assert_eq!(
            beside_title(&lines, "about animals"),
            Some("Claude: A numbat.".to_string())
        );
        // The title of a session is most often its first message: beside
        // it, that message says nothing new, and Claude's line shows.
        let lines = FoundLines::of(
            &remote::MessageMatch {
                yours: Some("Wallaby care".to_string()),
                claudes: Some("A wallaby needs room.".to_string()),
            },
            "wallaby",
        );
        assert_eq!(
            beside_title(&lines, "wallaby care (fork)"),
            Some("Claude: A wallaby needs room.".to_string())
        );
        assert_eq!(
            beside_title(&lines, "wallaby care and feeding in winter"),
            Some("Claude: A wallaby needs room.".to_string())
        );
        assert_eq!(
            beside_title(&lines, "marsupials"),
            Some("You: Wallaby care".to_string())
        );
    }

    /// A session's row names its machine too once the sidebar lists more
    /// than one: a folder of the same name on two machines read the same
    /// ("alpha · Nov 22" for both, in review on 2026-11-22).
    #[test]
    fn test_a_session_names_its_machine_when_there_are_several() {
        assert_eq!(&*session_place("alpha", &Some("devbox".to_string()), false), "alpha");
        assert_eq!(
            &*session_place("alpha", &Some("devbox".to_string()), true),
            "alpha · devbox"
        );
        assert_eq!(
            &*session_place("alpha", &None, true),
            format!("alpha · {}", machine_name(&None))
        );
    }
}
