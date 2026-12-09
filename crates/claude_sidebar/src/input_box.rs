//! The message box of a Claude tab. It is the Agent Panel's message editor
//! (mentions of files and symbols, pasted images, the slash command menu),
//! shown below the terminal. You write locally, with edit predictions, and
//! the message reaches Claude Code in one paste, so typing doesn't wait for
//! an SSH host on every key.
//!
//! Claude Code reads `@path` mentions when a message arrives, so mentions and
//! images become paths in the text. Its own image attachments load after the
//! paste and would miss the Enter that follows.
//!
//! The box reads the bottom of the terminal to tell whether Claude's input
//! row shows (see [`read_screen`]). While it does, the terminal leaves that
//! row out of view; while Claude shows a question or a list instead, the
//! keyboard goes to the terminal.

use std::{
    cell::Cell,
    ops::RangeInclusive,
    path::{Path, PathBuf},
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant, SystemTime},
};

use acp_thread::MentionUri;
use agent_client_protocol::schema::v1 as acp;
use agent_ui::{MessageEditor, MessageEditorEvent, SessionCapabilities, SharedSessionCapabilities};
use anyhow::{Context as _, Result};
use base64::Engine as _;
use claude_sessions::{ClaudeSessionStore, LastTurn, LiveStatus, SessionStats};
use collections::HashMap;
use copilot::HiddenText;
use editor::{
    Anchor, EditorMode, FoldPlaceholder, SizingBehavior, ToOffset as _,
    actions::Paste,
    display_map::{Crease, CreaseId},
};
use gpui::{
    AnyElement, App, AppContext as _, ClipboardEntry, ClipboardItem, Context, Entity, EntityId,
    ExternalPaths, FocusHandle, Focusable, Global, Image, ImageFormat, KeyContext, KeyDownEvent,
    Pixels, SharedString, Subscription, Task, WeakEntity, Window, canvas, img,
};
use parking_lot::RwLock;
use project::{AgentId, Project, ProjectPath};
use serde::{Deserialize, Serialize};
use settings::Settings as _;
use terminal::{Event as TerminalEvent, Modes, TaskStatus, Terminal};
use terminal_view::{
    BottomClip, DroppedFiles, InputArea, TerminalView, ToggleInputFocus, remote_upload,
};
use theme_settings::ThemeSettings;
use ui::{CircularProgress, KeyBinding, Tooltip, prelude::*, rems_from_px};
use util::{ResultExt as _, paths::PathStyle};
use workspace::{Panel as _, Workspace};

use crate::commands::{self, ClaudeModel};
use crate::usage::{self, Via};

gpui::actions!(
    claude_sidebar,
    [
        /// Switches Claude to its next permission mode, as Shift+Tab does in
        /// its own input row.
        CycleMode,
        /// Shows the message you sent before this one.
        PreviousMessage,
        /// Shows the message you sent after this one.
        NextMessage,
        /// Sends the messages Claude queued while it works right away, as
        /// Ctrl+X Ctrl+S does in its own input row.
        SendQueuedNow,
        /// Moves the shell command Claude runs to the background, as Ctrl+B
        /// does in its own input row, when the box is empty.
        RunInBackground,
        /// Copies the bottom of Claude's screen and what the message box
        /// reads there, written as a test, for a screen the box misreads.
        CopyClaudeScreen,
        /// Stops Claude while it works, as Escape does, and clears the
        /// message box while Claude is idle, as Ctrl+C does in its own
        /// input row.
        Interrupt,
        /// Shows Claude's detailed transcript, as Ctrl+O does in its own
        /// input row.
        ShowTranscript,
        /// Shows or hides Claude's list of tasks, as Ctrl+T does in its
        /// own input row.
        ToggleTasks,
        /// Searches the messages Claude remembers, as Ctrl+R does in its
        /// own input row, from an empty message box.
        SearchHistory,
        /// Has Claude draw its screen again, as Ctrl+L does in its own
        /// input row.
        RedrawScreen,
        /// Stops Claude's background agents, as Ctrl+X Ctrl+K does in its
        /// own input row.
        StopBackgroundAgents,
        /// Opens Claude's model picker, as Alt+P does in its own input row.
        PickModel,
        /// Turns Claude's thinking on or off, as Alt+T does in its own
        /// input row.
        ToggleThinking,
        /// Turns Claude's fast mode on or off, as Alt+O does in its own
        /// input row.
        ToggleFastMode,
    ]
);

/// The tallest input row of Claude's that is left out of view: a rule, the
/// input, a rule and a footer of up to five rows (a plugin's note, the mode
/// and a status line of its own can each take one). The terminal gets as many
/// rows beyond what shows as Claude's input row has, so the rows above it
/// stay in view; that changes the terminal's size only when the input row's
/// height does, as when the tab gets narrower and the footer wraps.
const MAX_HIDDEN_ROWS: usize = 8;
/// Rows the terminal gets beyond what Claude's input row takes when it first
/// shows in a tab: for the row of notes above the input row, which hides
/// with it, and for a footer row that comes later, such as a plugin's note
/// like the language coach's after each message. Too few, and a long
/// conversation moves by a row each time such a row comes or goes; each one
/// more is a row of a short conversation's top out of view. Also given when
/// the list of background tasks grows, which it does a row at a time.
const SPARE_ROWS: usize = 2;
/// How long Claude's screen must stay smaller than the terminal, and how
/// long apart two claims of the session's size are, see
/// `ClaudeInput::claim_session_size`.
const SIZE_CLAIM_DELAY: Duration = Duration::from_secs(1);
const SIZE_CLAIM_GAP: Duration = Duration::from_secs(5);
/// How long the terminal has a row less, see
/// `ClaudeInput::give_session_this_size`.
const SIZE_CLAIM_HOLD: Duration = Duration::from_millis(400);
/// How soon a tab whose session has another size looks again whether you
/// use this machine, see [`ClaudeInput::claim_session_size`].
const SIZE_RECHECK: Duration = Duration::from_secs(2);
/// Under this many columns the box's bottom row leaves out the context.
const NARROW_COLUMNS: usize = 24;

/// The time between the keys that close Claude's menu of commands, see
/// `ClaudeInput::submit`.
const MENU_KEY_GAP: Duration = Duration::from_millis(150);

/// Whether someone used this machine after `at`; where it can't tell, yes.
fn used_since(at: Instant, now: Instant) -> bool {
    recent_projects::disconnected_overlay::seconds_since_input()
        .and_then(|idle| Duration::try_from_secs_f64(idle).ok())
        .is_none_or(|idle| idle < now.saturating_duration_since(at))
}

/// How much longer until `SIZE_CLAIM_GAP` passed since `at`.
fn gap_left(at: Option<Instant>, now: Instant) -> Duration {
    at.map_or(Duration::ZERO, |at| {
        SIZE_CLAIM_GAP.saturating_sub(now.saturating_duration_since(at))
    })
}

/// What the preview script says when it opens a background session Claude
/// Code still has, which takes no message; the box sends it again then.
const PREVIEW_ATTACH_NOTE: &str = "your message goes once it shows";
/// Ctrl+U clearing Claude's input row goes in writes of this many keys, this
/// far apart, see `ClaudeInput::clear_claude_input`.
const CLEAR_KEYS_AT_ONCE: usize = 8;
const CLEAR_KEYS_GAP: Duration = Duration::from_millis(25);
/// How many rows at the bottom of the screen are read, enough for a
/// plugin's box between Claude's spinner and its input row.
const SCREEN_ROWS: usize = 24;
/// How long after Claude's list for going back last showed, text that
/// comes into Claude's input row counts as the message you went back to,
/// see [`ClaudeInput::take_claude_input`]: Claude puts it there as the list
/// closes.
const REWOUND_COMES: Duration = Duration::from_secs(3);
/// How long after a stop took effect, the screen showing Claude idle after
/// it showed it at work, a message in Claude's input row counts as the one
/// Claude put back. Claude Code 2.1.330 puts it back in the frame that
/// shows it idle (replayed frame by frame from its output on 2026-11-22);
/// the second is for a version that draws the empty row first.
const PUT_BACK_COMES: Duration = Duration::from_secs(1);
/// How long after the keys came back to the box from this tab's terminal,
/// text that comes into Claude's input row counts as what you typed there,
/// see [`ClaudeInput::take_claude_input`]: over SSH it shows a moment
/// after you typed it.
const TYPED_THERE_COMES: Duration = Duration::from_secs(2);
/// How long Claude's input row shows a message the box pasted, after
/// Claude checked a pasted image's path, with Claude idle and its screen
/// at rest, before Enter goes once more for it; and how long after the
/// paste the box stops waiting for a sign that Claude took the message,
/// so that the next message goes. See [`ClaudeInput::submit`].
const KEPT_AFTER: Duration = Duration::from_millis(800);
const CONFIRM_GIVES_UP: Duration = Duration::from_secs(5);
/// Once the box stopped waiting for a sign of its message, what Claude's
/// input row shows in its place counts when the terminal has been at
/// rest for this long: output that is still on its way over a slow link
/// comes mostly without such a gap.
const OTHER_TEXT_SETTLE: Duration = Duration::from_millis(500);
/// How long Claude gets to draw its screen after the box asked for it
/// (`REDRAW`), and how long a part of the pasted message has to stand in
/// Claude's input row unchanged from then on to count as text that
/// stays.
const ASKED_SCREEN_COMES: Duration = Duration::from_secs(5);
/// Ctrl+L: Claude Code draws its whole screen again, with its input row
/// as it is. See the wait behind a paste no screen has shown, in `send`.
const REDRAW: &[u8] = b"\x0c";
/// How long at most the bottom row says that a message went and Claude
/// hasn't shown it.
const SENT_UNSHOWN_LASTS: Duration = Duration::from_secs(300);
/// A message waits while text the box knows nothing of changed in Claude's
/// input row within this time: someone types there, in another terminal
/// or on another Mac, see [`ClaudeInput::take_out_before_send`].
const TYPING_THERE: Duration = Duration::from_secs(2);
/// A message goes into Claude's input row in pastes of at most this many
/// characters and lines each, see [`paste_pieces`].
const PASTE_PIECE_CHARS: usize = 400;
const PASTE_PIECE_LINES: usize = 2;
/// A change of what the screen shows counts once it lasts this long, as
/// Claude clears and draws again in steps.
const SCREEN_SETTLE: Duration = Duration::from_millis(300);
/// A terminal whose `ssh` started again after its connection dropped shows
/// the screen from before until the attach script runs and Claude draws:
/// a message waits this long after the start.
const RESPAWN_SETTLE: Duration = Duration::from_millis(1500);
/// A message sent this soon after Claude took a command still waits for
/// the screen to settle, as the send loop does at most four settles.
const COMMAND_SETTLE: Duration = Duration::from_millis(1200);
/// The focus moves to a question only after this long without typing, so
/// the next keys you press aren't taken as the answer.
const TYPING_PAUSE: Duration = Duration::from_secs(1);
/// For this long after the keys went to what Claude shows without an act
/// of yours at it, what you type is still taken as meant for the box, see
/// `handed_at`.
const QUESTION_GUARD: Duration = Duration::from_millis(1500);
/// And for this long an Enter typed there goes nowhere.
const ENTER_GUARD: Duration = Duration::from_millis(500);
/// A second Escape this soon after the first clears the box's text, as in
/// Claude's own input row, whose "esc again to clear" showed 0.5 s after
/// the key and was gone after 1 s, and where a second Escape 300 ms later
/// cleared and one 1500 ms later didn't (Claude Code 2.1.330, drawn in a
/// terminal outside Zed on 2026-11-21).
const ESCAPE_AGAIN: Duration = Duration::from_secs(1);
/// For this long after an Escape or Ctrl+C of the box stopped Claude, the
/// next ones are more of the same and leave the box's text alone, see
/// [`ClaudeInput::stopped_just_now`]: the owner's Escapes come in runs, as
/// four within 0.7 s (the Mac mini's usage record, 2026-11-18 22:47:44).
const STOP_REPEATS: Duration = Duration::from_secs(1);
/// How long the box's bottom row tells why a key did nothing.
const KEY_HINT: Duration = Duration::from_secs(3);
/// What the bottom row says for a message that is nothing but "!", which
/// stays in the box, see [`ClaudeInput::send_message`].
const LONE_BANG: &str = "A lone \"!\" only opens Claude's shell mode: write the command behind it";
/// After an Escape of the box closed a panel or cancelled a question, the
/// next one doesn't go to Claude for this long, see `closed_at`.
const CLOSE_SETTLE: Duration = Duration::from_millis(500);
/// A screen the box can't read counts as something of Claude's that an
/// Escape closes once it showed for this long, see
/// [`ClaudeInput::shows_what_escape_closes`].
const UNREAD_SETTLE: Duration = Duration::from_secs(1);
/// What Claude shows this soon after it took a command the box sent, as
/// /model's picker, is that command's: it takes the keys without the
/// typing pause, as you sent the command to answer it. Long enough for the
/// host to tell the session's size first (up to 1.5 s).
const COMMAND_ANSWER: Duration = Duration::from_secs(3);
/// A message waits this long for Claude's input row, then goes back into
/// the box: what goes into a panel or list of Claude's is lost. It never
/// goes into a question of Claude's.
const READY_TIMEOUT: Duration = Duration::from_secs(10);
/// A message that waits for Claude's input row says so once it waited this
/// long. In a tab opened a moment ago the input row is there within 0.6 s
/// (`sendlat.py opened` of 2026-11-18: 612 to 630 ms), and "Waiting for
/// Claude…" with the message's row above the text moved the box's top edge
/// up by 23 px and back in that time.
const WAITING_NOTE_AFTER: Duration = Duration::from_secs(1);
/// While Claude starts (its input row never showed in this tab yet) a
/// message waits this long: with plugins and MCP servers over SSH, Claude
/// can take longer than `READY_TIMEOUT` and drops what it gets meanwhile.
const STARTUP_TIMEOUT: Duration = Duration::from_secs(90);
/// The preview's script titles its tab `claude` as soon as it read the
/// message; a message it didn't read by then comes back into the box.
const PREVIEW_READ_TIMEOUT: Duration = Duration::from_secs(3);
/// The preview's script titles its tab so when Claude didn't start, see
/// `preview.rs`.
const PREVIEW_NOT_STARTED_TITLE: &str = "claude preview: not started";
/// The preview's script titles its tab so right before it gives the message
/// to a session it starts, in the background or in the tab; when that fails,
/// `PREVIEW_NOT_STARTED_TITLE` follows. The sidebar reads both handoff
/// titles too.
/// What a paste or drop of an image or file says while a message waits
/// for its image to land.
const FOLDERS_STAY_HERE: &str = "Only files go to the host; drop the files in the folder.";

/// What a drop or paste says of files larger than go to the host.
fn too_large_for_host(paths: &[PathBuf]) -> String {
    let megabytes = remote_upload::MAX_BYTES / 1024 / 1024;
    match paths {
        [path] => {
            let name = path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| path.to_string_lossy().into_owned());
            format!("{name} is larger than {megabytes} MB, the most that goes to the host.")
        }
        _ => format!(
            "{} files are larger than {megabytes} MB, the most that goes to the host.",
            paths.len()
        ),
    }
}

const IMAGE_STILL_PASTING: &str =
    "The image before is still pasting. Add this one again once the message went.";

pub(crate) const PREVIEW_SENT_TITLE: &str = "claude preview: sent";
/// The preview's script titles its tab so when it opens a background session
/// Claude Code still has, which takes no message: the box sends it again
/// once Claude's input row shows. The title lasts until Claude gives its own,
/// unlike `PREVIEW_ATTACH_NOTE`, which `claude attach` soon covers.
pub(crate) const PREVIEW_ATTACH_TITLE: &str = "claude preview: attach";
const MAX_LINES: u32 = 10;
const DRAFTS: &str = "claude_sidebar_input_drafts";
/// How many messages sent from the box its draft keeps for Up and Down.
const MAX_SAVED_SENT: usize = 50;
const PLACEHOLDER: &str = "Message Claude. @ to add files, / for commands";
/// Commands need a running Claude, which a preview starts with its first
/// message.
const PREVIEW_PLACEHOLDER: &str = "Message Claude. @ to add files";

/// The box's placeholder, which names the tab's agent.
fn placeholder_for(agent: claude_sessions::Agent) -> String {
    match agent.channel() {
        claude_sessions::Channel::Screen => PLACEHOLDER.to_string(),
        claude_sessions::Channel::Extension => {
            format!("Message {}. @ to add files, / for commands", agent.label())
        }
    }
}

/// Claude Code's permission modes. Shift+Tab goes through them as manual,
/// accept edits, plan, bypass, auto (2.1.302); auto mode is in the cycle
/// only for models that have it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Mode {
    Manual,
    AcceptEdits,
    Plan,
    Auto,
    BypassPermissions,
}

impl Mode {
    const ALL: [Mode; 5] = [
        Mode::Manual,
        Mode::AcceptEdits,
        Mode::Plan,
        Mode::Auto,
        Mode::BypassPermissions,
    ];

    fn label(self) -> &'static str {
        match self {
            Mode::Manual => "manual mode",
            Mode::AcceptEdits => "accept edits",
            Mode::Plan => "plan mode",
            Mode::Auto => "auto mode",
            Mode::BypassPermissions => "bypass permissions",
        }
    }

    /// How the box's bottom row names the mode.
    fn short_label(self) -> &'static str {
        match self {
            Mode::Manual => "Manual",
            Mode::AcceptEdits => "Accept edits",
            Mode::Plan => "Plan",
            Mode::Auto => "Auto",
            Mode::BypassPermissions => "Bypass",
        }
    }

    fn title(self) -> &'static str {
        match self {
            Mode::Manual => "Manual mode",
            Mode::AcceptEdits => "Accept edits",
            Mode::Plan => "Plan mode",
            Mode::Auto => "Auto mode",
            Mode::BypassPermissions => "Bypass permissions",
        }
    }

    fn description(self) -> &'static str {
        match self {
            Mode::Manual => "Claude asks before edits and commands.",
            Mode::AcceptEdits => "File edits go through; commands still ask.",
            Mode::Plan => "Claude reads and plans, and changes nothing.",
            Mode::Auto => "Claude decides which actions need your OK.",
            Mode::BypassPermissions => "Claude runs every tool without asking.",
        }
    }

    fn icon(self) -> IconName {
        match self {
            Mode::Manual => IconName::Lock,
            Mode::AcceptEdits => IconName::Pencil,
            Mode::Plan => IconName::ListTodo,
            Mode::Auto => IconName::Sparkle,
            Mode::BypassPermissions => IconName::LockOff,
        }
    }

    /// By how much Claude may do without asking, from plan mode, which
    /// changes nothing, to bypassing permissions.
    fn color(self) -> Color {
        match self {
            Mode::Plan => Color::Info,
            Mode::Manual => Color::Muted,
            Mode::AcceptEdits => Color::Success,
            Mode::Auto => Color::Warning,
            Mode::BypassPermissions => Color::Error,
        }
    }

    /// The mode a footer row starts with, as in "⏵⏵ accept edits on". A
    /// narrow tab cuts it ("⏵⏵ bypass …"); the first word tells the modes
    /// apart.
    fn in_footer(row: &str) -> Option<Mode> {
        let row = row.trim_start();
        let row = row
            .strip_prefix("⏵⏵")
            .or_else(|| row.strip_prefix('⏸'))?
            .trim_start();
        let word = row
            .split([' ', '…'])
            .next()
            .filter(|word| !word.is_empty())?;
        let first_word = |mode: &Mode| mode.label().split(' ').next().unwrap_or_default();
        if let Some(mode) = Mode::ALL.into_iter().find(|mode| first_word(mode) == word) {
            return Some(mode);
        }
        // A narrow terminal cuts the footer, as to "⏵⏵ by".
        let mut cut = Mode::ALL
            .into_iter()
            .filter(|mode| word.len() >= 2 && first_word(mode).starts_with(word));
        let mode = cut.next()?;
        cut.next().is_none().then_some(mode)
    }

    /// A terminal of about 12 columns leaves only "⏵⏵" of the footer, which
    /// doesn't tell the mode.
    fn cut_off_footer(row: &str) -> bool {
        let row = row.trim_start();
        row.strip_prefix("⏵⏵")
            .or_else(|| row.strip_prefix('⏸'))
            .is_some_and(|rest| rest.trim().trim_end_matches('…').chars().count() < 2)
    }
}

/// The drafts saved in this run, by session id; `None` for one emptied.
#[derive(Default)]
struct LatestDrafts(HashMap<String, Option<String>>);

impl Global for LatestDrafts {}

/// The messages boxes sent last in each session, as the box held them
/// (images included), with the box that sent them and when: a box of the
/// same session in another window that holds the same, its draft from
/// before, drops it. Per session, as a send in another session says nothing
/// about this one.
#[derive(Default)]
struct SentMessages(HashMap<String, Vec<SentMessage>>);

/// A send of a box: the box, a hash of what it held (`identity_hash`, as an
/// image's data would take much room) and when.
#[derive(Clone)]
struct SentMessage {
    sender: EntityId,
    identity: u64,
    /// A hash of the box's text, mentions as their links: the same also
    /// while an image of the message still loads, which `identity` reads as
    /// a link while the sending box has the image's data.
    text: u64,
    at: Instant,
}

/// The sends kept per session: a box waiting for its image can miss the one
/// it matches when another send of the session follows soon after.
const SENT_MESSAGES_KEPT: usize = 8;

fn identity_hash(identity: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    identity.hash(&mut hasher);
    hasher.finish()
}

impl Global for SentMessages {}

/// What the box reads to tell whether Claude took the message it pasted,
/// see [`ClaudeInput::submit`].
struct ConfirmLook {
    /// This tab's terminal has the keys.
    terminal_has_keys: bool,
    /// Claude's input row shows, and Claude works.
    prompt: bool,
    working: bool,
    /// Claude asks a question.
    question: bool,
    /// Claude's input row holds the message.
    in_row: bool,
    /// As "[Image #1]" in place of the paths the box pasted.
    as_images: bool,
    /// And nothing else.
    alone: bool,
    /// Claude's input row holds text that is neither the message nor a
    /// part of it.
    other_text: bool,
    /// Claude's input row ends with an empty line.
    broken: bool,
    /// Claude checks a pasted image's path.
    pasting: bool,
    /// See [`ClaudeInput::shown_as_message`] and
    /// [`ClaudeInput::in_transcript`].
    shown: usize,
    in_transcript: usize,
    /// How often the terminal got output.
    wakeups: u64,
}

/// What a message finds in Claude's input row on its way, see
/// [`ClaudeInput::take_out_before_send`].
enum BeforeSend {
    Empty,
    /// Text to clear first: its rows, and whether the row is in shell mode.
    Clear { rows: usize, shell: bool },
    /// The message the box pasted last, which no screen showed taken:
    /// the message waits for the row to show without it.
    Shown,
    /// Text that still changes: the message waits.
    Wait,
}

/// What the terminal shows where the message the box pasted last should
/// be, while no screen has shown it as the box wrote it, see
/// [`ClaudeInput::unshown_paste`].
#[derive(Clone, PartialEq)]
enum UnshownPaste {
    /// Not Claude's input row.
    OtherScreen,
    /// A part of the message, here without its spaces: it may still be
    /// coming in.
    Part(String),
    /// Claude's input row, empty or with other text.
    NotThere,
}

/// What the bottom of the terminal shows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Screen {
    /// Claude's input row: a rule, rows starting with `❯` (`!` in shell
    /// mode), a rule and a footer.
    Prompt {
        /// From the upper rule to the bottom of the screen.
        rows: usize,
        mode: Option<Mode>,
        /// A spinner row or the footer's "esc to interrupt" shows.
        working: bool,
        /// The footer's row with the mode shows all Claude put in it, so
        /// one without "esc to interrupt" tells that Claude is idle; see
        /// [`footer_row_is_whole`].
        footer_whole: bool,
        /// The conversation ends with Claude's row for a turn that is over
        /// while its agents still run in the background, see
        /// [`is_agents_wait_row`].
        waits_for_agents: bool,
        /// A plugin's note in the footer, such as "bedrock-tools: …" after
        /// its "⚠".
        plugin_note: String,
        /// What the footer tells of this session's own work in the
        /// background, such as "1 shell · PR #189" ([`footer_extras`]).
        extras: String,
        /// What waits in Claude's input row, one row per line: text typed
        /// or pasted into the terminal, or a message Claude put back after
        /// an interruption.
        input: String,
        /// The rows under the footer where Claude lists the agents and
        /// workflows that run in the background, with the empty row above
        /// them. They hide with the input row.
        list_rows: usize,
        /// Empty rows right above the input row, which the box can hide too.
        blank_above: usize,
    },
    /// Claude asks something and waits for the answer: a list to pick
    /// from, such as the folder trust check, AskUserQuestion or /model.
    Question,
    /// Claude starting, or anything else.
    Other,
}

fn is_rule(row: &str) -> bool {
    let row = row.trim();
    row.starts_with('─') && row.chars().filter(|char| *char == '─').count() >= 8
}

/// The rule above Claude's input row, which can carry the session's name
/// near its end ("──── my-session ─"); in a narrow tab the name may take
/// all but the last dash. Under a question Claude draws the same rule,
/// see [`shows_question`].
fn is_upper_rule(row: &str) -> bool {
    is_rule(row) || row.trim_end().ends_with(" ─")
}

/// What Claude shows in place of its footer while it checks whether a
/// pasted path ending in an image's file name names the image on the
/// clipboard, a second or more for a big one; an Enter then gets dropped.
const PASTING: &str = "Pasting…";

/// Words Claude Code 2.1.301 shows in the footer under its input row.
const FOOTER_MARKERS: &[&str] = &[
    PASTING,
    "⏵⏵",
    "⏸",
    "for shortcuts",
    "for shell mode",
    "for agents",
    "esc to interrupt",
    "shift+tab",
    "paste again to expand",
];

/// "esc to interrupt" cut short by a narrow tab, such as "e…" or "esc …".
fn is_cut_interrupt_hint(part: &str) -> bool {
    part.strip_suffix('…')
        .map(str::trim_end)
        .is_some_and(|start| !start.is_empty() && "esc to interrupt".starts_with(start))
}

/// The columns Claude's footer row needs after its mode for the least it
/// shows of "esc to interrupt", " · e…", and the two it leaves empty at the
/// tab's right edge (Claude Code 2.1.322).
const INTERRUPT_HINT_ROOM: usize = 7;

/// Whether the footer's row with the mode, in a tab `width` columns wide,
/// shows all Claude put in it. Claude cuts what comes after the mode with
/// "…", gives it no column at all when the mode leaves none ("… (shift+tab
/// to cycle) ·"), and folds a mode that is too long itself at a word,
/// showing its first row. With "bypass permissions on (shift+tab to
/// cycle)" a tab of 52 columns or fewer never shows "esc to interrupt", not
/// even as "e…", which one of 54 columns shows, and Claude Code draws no
/// spinner row while a reply's text comes in: such a screen doesn't tell
/// whether Claude works. Until 2026-11-19 it counted as an idle Claude: on
/// a test instance, in tabs of 52 columns, Claude read as idle 0.2 s into a
/// turn of 2.2 s and again with every reply's text (`sendwait.py` and
/// `footer_probe.py` on 2026-11-19, Claude Code 2.1.322).
fn footer_row_is_whole(row: &str, width: usize) -> bool {
    let row = row.trim_end();
    if row.ends_with(['·', '…']) {
        return false;
    }
    row.contains(" · ") || row.chars().count() + INTERRUPT_HINT_ROOM <= width
}

/// Claude's row while it works: a spinner glyph and a few words ending in
/// "…", with the time so far once a few seconds passed, as in "✽ Sautéing…",
/// "· Enchanting… (4s · ↓ 123 tokens)" and "✻ Compacting conversation… (2s)".
/// Claude draws it at the start of the row; a reply's rows are indented, so
/// a reply that quotes one doesn't count.
fn is_spinner_row(row: &str) -> bool {
    let mut chars = row.chars();
    let starts_with_glyph =
        chars.next().is_some_and(|glyph| "·✢✳✶✻✽*".contains(glyph)) && chars.next() == Some(' ');
    let rest = chars.as_str();
    let state = rest.split(" (").next().unwrap_or(rest).trim_end();
    starts_with_glyph
        && state.chars().count() > 1
        && state.ends_with('…')
        && state.split(' ').count() <= 4
}

/// The hint under Claude's lists.
/// Claude's banner at the top: its title, or its picture, as when a plugin's
/// note covers the title in a narrow tab. Claude draws a short conversation
/// at the top of its screen.
fn is_short_conversation(rows: &[String]) -> bool {
    let banner_rows = &rows[..rows.len().min(4)];
    banner_title(banner_rows).is_some()
        || banner_rows
            .iter()
            .any(|row| row.contains("▛███▜") || row.contains("▜█████▛"))
}

/// Claude's list of background sessions, `claude agents`, read from Claude's
/// own input box: its footer under the last rule (folded rows joined) starts
/// with "enter to" ("enter to open", "enter to create"), as Claude's own
/// footer never does, or tells that the session the tab showed ended; or its
/// input row between the last two rules holds the list's placeholder. Words
/// above the input box don't count, as a reply can have them too, such as
/// one about this sidebar.
fn is_session_list(rows: &[String]) -> bool {
    let mut end = rows.len();
    while end > 0 && rows[end - 1].trim().is_empty() {
        end -= 1;
    }
    let Some(lower_rule) = (end.saturating_sub(16)..end)
        .rev()
        .find(|&ix| is_rule(&rows[ix]))
    else {
        return false;
    };
    // Only Claude's own input box tells, as a reply above can quote the
    // list's words: its footer under the last rule, which a narrow tab
    // folds over several rows, and its input row with the placeholder.
    let footer = rows[lower_rule + 1..end]
        .iter()
        .map(|row| row.trim())
        .skip_while(|row| row.is_empty())
        .take_while(|row| !row.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    let list_footer = footer.starts_with("enter to")
        || footer.contains("enter to open ·")
        // "That session ended", "That session was stopped".
        || footer.starts_with("That session ")
        || footer.contains("back to the list");
    let placeholder = || {
        (lower_rule.saturating_sub(MAX_HIDDEN_ROWS)..lower_rule)
            .rev()
            .find(|&ix| is_upper_rule(&rows[ix]))
            .is_some_and(|upper_rule| {
                rows[upper_rule + 1..lower_rule]
                    .iter()
                    .map(|row| row.trim())
                    .collect::<Vec<_>>()
                    .join(" ")
                    .starts_with("❯ describe a task")
            })
    };
    list_footer || placeholder()
}

/// The row of key hints under Claude's lists and panels, its parts
/// separated by " · ": one of them tells what Esc or Enter does there. The
/// words after the key change with the version of Claude Code and the
/// panel, as "Esc to cancel" (/help of 2.1.322), "Esc to close" (/help,
/// /resume and /permissions of 2.1.327), "Esc to go back" (/config) and
/// "Enter to save" (/model); before 2026-11-19 only "Esc to cancel",
/// "Enter to confirm" and "Enter to select" counted, anywhere in a row, and
/// /help, /resume, /permissions and /config of 2.1.327 read as something
/// else. A sentence that
/// names the keys, as "Press Enter to show it here" under a tab that
/// watches, starts no part with them. A part can start a row, after a
/// "·" that a narrow tab folded to there, see [`is_question`].
fn is_list_hint(row: &str) -> bool {
    row.split('·').any(|part| {
        let part = part.trim_start();
        part.starts_with("Esc to ") || part.starts_with("Enter to ")
    })
}

/// Claude waits for a pick from a list: the hint under its lists, or a
/// numbered option with the selection mark.
///
/// Claude folds a hint wider than the tab at its words, of which "·" is
/// one, so the part that tells can start a row with its "·" ("· Esc to
/// close") or go over two ("… · Esc" and "to close", "… · Esc to" and
/// "close"): the rows that follow each other with no empty row between are
/// also read as one. Until 2026-11-19 each row was read alone and the
/// parts were split at " · ", which found none of the three: /resume of
/// Claude Code 2.1.327 read as something else in tabs of 30 to 32, 37 to
/// 39, 47 to 50, 65 and 66 columns (drawn at every width from 30 to 85 in
/// a terminal outside Zed), and so did /resume of 2.1.322 at 70 columns,
/// which was a question until the parts were split, earlier that day.
fn is_question(rows: &[String]) -> bool {
    rows.iter().any(|row| {
        let row = row.trim();
        is_list_hint(row)
            || row
                .strip_prefix('❯')
                .map(str::trim_start)
                .is_some_and(|option| {
                    option
                        .chars()
                        .next()
                        .is_some_and(|digit| digit.is_ascii_digit())
                        && option.contains(". ")
                })
    }) || rows
        .split(|row| row.trim().is_empty())
        .filter(|folded| folded.len() > 1)
        .any(|folded| {
            let joined = folded
                .iter()
                .map(|row| row.trim())
                .collect::<Vec<_>>()
                .join(" ");
            is_list_hint(&joined)
        })
}

/// Claude asks something on the screen: [`is_question`] in the rows after
/// the last rule, or on the whole screen when it has none. Claude's lists
/// and panels put their hint after the last rule (AskUserQuestion, the
/// folder trust check) or draw no rule (/model, /status, /help, which have
/// a border of `▔`), while the conversation, which can quote the hint's
/// words or a message starting "1. ", is above the rule, as in the
/// transcript view of Ctrl+O. The fullscreen renderer
/// (`CLAUDE_CODE_NO_FLICKER`) draws a list such as the folder trust check at
/// the top of a tall screen, so the whole screen counts.
///
/// For a session with a name, Claude Code (2.1.322 and 2.1.327) closes
/// AskUserQuestion and a permission question with the rule that carries the
/// name, under the hint, as it draws above its input row: a rule in the last
/// row of the screen that isn't empty ends the question and is no rule to
/// look after. Before 2026-11-19 it was, nothing came after it, and every
/// question of a session with a name read as something else: the keys
/// reached the question 2.5 to 4.7 s late, and a message sent meanwhile
/// came back after 10 s (`out/question-ask-s1-capture.json` of 2026-11-18).
/// The transcript view ends with its own hint under its rule in both
/// versions, also in a session with a name.
fn shows_question(screen: &[String]) -> bool {
    let end = screen
        .iter()
        .rposition(|row| !row.trim().is_empty())
        .map_or(0, |last| last + 1);
    let end = match screen[..end].last() {
        Some(last) if is_upper_rule(last) => end - 1,
        _ => end,
    };
    let rows = &screen[..end];
    let start = rows
        .iter()
        .rposition(|row| is_rule(row))
        .map_or(0, |rule| rule + 1);
    is_question(&rows[start..])
}

/// Claude's list for going back to an earlier message, which two Escapes
/// at its empty input row or /rewind open, and the question it leads to
/// ("Restore conversation", "Never mind"): both are titled "Rewind" under a
/// border of `▔` and are questions (Claude Code 2.1.330, drawn in a
/// terminal outside Zed on 2026-11-21).
fn shows_rewind(screen: &[String]) -> bool {
    let titled = screen
        .iter()
        .rposition(|row| row.trim_start().starts_with('▔'))
        .and_then(|border| screen[border + 1..].iter().find(|row| !row.trim().is_empty()))
        .is_some_and(|title| title.trim() == "Rewind");
    titled && shows_question(screen)
}

/// Claude's search through the messages it remembers (Ctrl+R), by the hint
/// under its list: "↑/↓ to navigate · ctrl+s to change scope · Enter to use
/// · Esc to cancel" (Claude Code 2.1.330, drawn in a terminal outside Zed
/// on 2026-11-21). Enter there puts the chosen message into Claude's input
/// row, as going back does.
fn shows_history_search(screen: &[String]) -> bool {
    screen
        .iter()
        .rev()
        .filter(|row| !row.trim().is_empty())
        .take(3)
        .any(|row| row.contains("ctrl+s to change scope"))
}

/// A view of Claude's that one of its own keys opens from the box, told
/// by what it shows (Claude Code 2.1.330, each drawn in a terminal outside
/// Zed on 2026-11-21): the keys go to the view that key opens and to
/// nothing else, see [`ClaudeInput::shows_awaited_view`].
#[derive(Clone, Copy, Debug, PartialEq)]
enum ClaudeView {
    /// Ctrl+O: "Showing detailed transcript · ctrl+o to toggle · …" in
    /// place of the input row.
    Transcript,
    /// Alt+P: "Select model" over its list, "… Enter to save · Esc to
    /// cancel" under it.
    ModelPicker,
    /// Ctrl+R, see [`shows_history_search`].
    HistorySearch,
    /// Down and Enter: a background task ("← to go back · x to stop ·
    /// Enter/Space to close · Esc to close").
    BackgroundTasks,
}

impl ClaudeView {
    fn shows(self, screen: &[String]) -> bool {
        let last_rows = || screen.iter().rev().filter(|row| !row.trim().is_empty()).take(3);
        match self {
            ClaudeView::Transcript => {
                last_rows().any(|row| row.contains("Showing detailed transcript"))
            }
            ClaudeView::ModelPicker => {
                last_rows().any(|row| row.contains("Esc to cancel"))
                    && screen.iter().any(|row| row.trim() == "Select model")
            }
            ClaudeView::HistorySearch => shows_history_search(screen),
            ClaudeView::BackgroundTasks => last_rows().any(|row| row.contains("Esc to close")),
        }
    }
}

/// Finds Claude's input row in the bottom rows of the screen.
pub(crate) fn read_screen(screen: &[String]) -> Screen {
    let rows = &screen[screen.len().saturating_sub(SCREEN_ROWS)..];
    // Claude's list of background sessions, as after /exit in a background
    // session's tab, has an input row too, whose text starts a new session.
    if is_session_list(rows) {
        return Screen::Other;
    }
    // A long message Claude put back after a stop can fill more than the
    // bottom rows.
    match read_prompt(screen) {
        Some(prompt) => prompt,
        None if shows_question(screen) => Screen::Question,
        None => Screen::Other,
    }
}

/// The preview's input box at the bottom of the screen, as `preview.rs`
/// draws it while its script waits for a message: the last `❯` row (with the
/// rows a message of several lines takes), the rule under it and the hint
/// down to the bottom, whose rows a narrow tab folds (`fold -s`), so they are
/// read joined. Words of a conversation above that quote the hint don't
/// count. The index of the `❯` row.
fn preview_input_row(rows: &[String]) -> Option<usize> {
    let mut end = rows.len();
    while end > 0 && rows[end - 1].trim().is_empty() {
        end -= 1;
    }
    let input = (end.saturating_sub(MAX_HIDDEN_ROWS * 4)..end)
        .rev()
        .find(|&ix| rows[ix].trim_start().starts_with('❯'))?;
    let rule = (input + 1..end).find(|&ix| is_rule(&rows[ix]))?;
    let hint = rows[rule + 1..end]
        .iter()
        .map(|row| row.trim())
        .filter(|row| !row.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    hint.starts_with("Claude starts when").then_some(input)
}

/// The rows from the preview's input row to the bottom of the screen: `❯`,
/// a rule and the hint under it, see `preview.rs`.
fn preview_input_rows(rows: &[String]) -> Option<usize> {
    let input = preview_input_row(rows)?;
    // The rule above the preview's input row goes with it.
    let start = if input > 0 && is_rule(&rows[input - 1]) {
        input - 1
    } else {
        input
    };
    let count = rows.len() - start;
    // A very narrow tab folds the hint into many rows.
    (count <= MAX_HIDDEN_ROWS * 2).then_some(count)
}

/// The preview's hint under its input row shows while its script waits for
/// a message (`preview.rs` hides it once it read one).
fn preview_shows_hint(rows: &[String]) -> bool {
    preview_input_row(rows).is_some()
}

/// What the preview's script printed after it read your message: the rows
/// under its input row, the last one that starts with `❯`.
fn below_preview_input(rows: &[String]) -> &[String] {
    let input = rows
        .iter()
        .rposition(|row| row.trim_start().starts_with('❯'));
    input.map_or(&[], |input| &rows[input + 1..])
}

/// The row Claude ends a turn with in place of "✻ Sautéed for 2s" while
/// agents or workflows it started in the background still run: "✻ Waiting
/// for 1 background agent to finish", or "… for 2 background agents and 1
/// dynamic workflow to finish" (Claude Code 2.1.309 on the screen, the
/// words of 2.1.328 read in its program). The turn is over then and Claude
/// takes a message at once, while the host says busy until the last of
/// them ended.
fn is_agents_wait_row(row: &str) -> bool {
    let mut chars = row.chars();
    chars.next().is_some_and(|glyph| "·✢✳✶✻✽*".contains(glyph))
        && chars
            .as_str()
            .strip_prefix(" Waiting for ")
            .is_some_and(|rest| rest.starts_with(|char: char| char.is_ascii_digit()))
}

/// `/btw <question>`, which Claude answers in a panel of its own without
/// waiting for its turn to end.
fn is_side_question(text: &str) -> bool {
    text.trim_start()
        .strip_prefix("/btw ")
        .is_some_and(|question| !question.trim().is_empty())
}

/// The commands Claude Code runs the moment they come while it works,
/// over its work, which goes on: each pasted with Enter during a turn, in
/// a terminal outside Zed or from the box, with Claude Code 2.1.330 on
/// 2026-11-21. With them their other names, which the box's menu doesn't
/// list: /cost and /stats open /usage's panel, /settings /config's,
/// /allowed-tools /permissions', /bashes /tasks', and /quit is /exit.
/// The same day Claude Code kept these in its own queue until the turn
/// ended: /agents, /branch, /clear (/reset, /new), /compact, /context,
/// /copy, /diff, /doctor, /export, /ide, /memory, /mobile, /output-style,
/// /plan, /powerup, /recap, /release-notes, /resume (/continue), /rewind
/// (/checkpoint), /scroll-speed, /vim. A command of neither list waits
/// as those do, see `holds_command`.
const RUNS_WHILE_CLAUDE_WORKS: &[&str] = &[
    "add-dir",
    "allowed-tools",
    "bashes",
    "config",
    "cost",
    "effort",
    "exit",
    "fast",
    "help",
    "hooks",
    "mcp",
    "model",
    "permissions",
    "plugin",
    "quit",
    "settings",
    "skills",
    "stats",
    "status",
    "tasks",
    "theme",
    "usage",
    "workflows",
];

/// The command leaves the session for Claude's list of sessions: /exit,
/// its other name /quit, and /background (Claude Code 2.1.330 in a tab of
/// 30 columns on 2026-11-21; /clear, /branch and /fork stay at an input
/// row). What you type into that list starts a new session.
fn leaves_for_session_list(text: &str) -> bool {
    matches!(command_name(text), Some("exit" | "quit" | "background"))
}

/// The name of the command a message starts with: "/name" up to the first
/// space. A path has more than the one "/" and is none.
fn command_name(text: &str) -> Option<&str> {
    let name = text
        .trim_start()
        .strip_prefix('/')?
        .split(char::is_whitespace)
        .next()
        .unwrap_or_default();
    (!name.contains('/')).then_some(name)
}

/// The rows of the terminal's screen, at least the bottom `SCREEN_ROWS`.
/// The height of a line of the box, rounded as the editor rounds its rows;
/// otherwise a scrolled box shows a sliver of the row above.
fn box_line_height(cx: &App) -> Pixels {
    let settings = ThemeSettings::get_global(cx);
    (settings.agent_buffer_font_size(cx) * settings.buffer_line_height.value()).round()
}

fn screen_rows(terminal: &Terminal) -> Vec<String> {
    terminal.screen_bottom_rows(terminal.viewport_lines().max(SCREEN_ROWS))
}

/// What Claude's footer tells of this session's own work in the background:
/// its shells, monitors and workflows, and the pull requests it opened, as
/// "1 shell · PR #189". "← 11 agents" counts every background session of the
/// host, the same in each tab, and stays out, as do the hints.
fn footer_extras(footer: &[String]) -> String {
    let mut extras: Vec<&str> = Vec::new();
    for part in footer.iter().flat_map(|row| row.split(" · ")) {
        let part = part.trim().trim_end_matches('…').trim();
        let pull_request = part
            .strip_prefix("PR #")
            .or_else(|| part.strip_prefix("MR !"))
            .is_some_and(|number| !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit()));
        let counted = part.split_once(' ').is_some_and(|(count, what)| {
            !count.is_empty()
                && count.bytes().all(|byte| byte.is_ascii_digit())
                && matches!(
                    what,
                    "shell" | "shells" | "monitor" | "monitors" | "workflow" | "workflows"
                        | "background task" | "background tasks"
                )
        });
        if (pull_request || counted) && !extras.contains(&part) {
            extras.push(part);
        }
    }
    extras.join(" · ")
}

fn read_prompt(rows: &[String]) -> Option<Screen> {
    let mut end = rows.len();
    while end > 0 && rows[end - 1].trim().is_empty() {
        end -= 1;
    }
    // Under the footer, after an empty row, Claude can list the agents and
    // workflows that run in the background, one row each.
    let lower_rule = (end.saturating_sub(16)..end)
        .rev()
        .find(|&ix| is_rule(&rows[ix]))?;
    let footer_end = (lower_rule + 1..end)
        .skip_while(|&ix| rows[ix].trim().is_empty())
        .find(|&ix| rows[ix].trim().is_empty())
        .unwrap_or(end);
    let footer = &rows[lower_rule + 1..footer_end];
    let footer_text = footer
        .iter()
        .map(|row| row.trim())
        .collect::<Vec<_>>()
        .join(" ");
    if footer.is_empty()
        || !FOOTER_MARKERS
            .iter()
            .any(|marker| footer_text.contains(marker))
    {
        return None;
    }
    // A long message Claude put back after a stop can take more rows than
    // the box hides; the rows between the rules still tell it.
    let upper_rule = (0..lower_rule)
        .rev()
        .find(|&ix| is_upper_rule(&rows[ix]) || !is_input_row(&rows[ix]))
        .filter(|&ix| is_upper_rule(&rows[ix]))?;
    let first_input = rows[upper_rule + 1].trim_start();
    // Of a text taller than its input row allows, Claude shows the rows
    // around the cursor, without the first one and its `❯`, and says in
    // the rule how many are above ("─── ↑ 102 more ───"). Read as
    // something else until 2026-11-21, such a row made the box say "Claude
    // shows something above" and give the keys to the terminal: over a
    // slow connection (netem, 150 ms and 200 kbit/s, or 400 ms) for the
    // 1.5 to 5 s a message of 120 lines showed there on its way.
    let scrolled = rows[upper_rule].contains('↑') && rows[upper_rule].contains(" more ");
    if upper_rule + 1 == lower_rule
        || !(first_input.starts_with('❯') || first_input.starts_with('!') || scrolled)
    {
        return None;
    }
    // Plugins can put a note above the mode.
    let mode = footer.iter().find_map(|row| Mode::in_footer(row));
    // A narrow tab cuts "esc to interrupt" off the footer, so the spinner
    // row above the input row, such as "✻ Flowing… (12s · thinking)", tells
    // too. Tips, queued messages and plugins' boxes can sit between the two.
    let spinning = rows[upper_rule.saturating_sub(SCREEN_ROWS)..upper_rule]
        .iter()
        .any(|row| is_spinner_row(row));
    let interrupt_hint = footer
        .iter()
        .flat_map(|row| row.split(" · "))
        .any(|part| part.trim().starts_with("esc to") || is_cut_interrupt_hint(part.trim()));
    // The rules are as wide as the tab.
    let footer_whole = footer
        .iter()
        .find(|row| Mode::in_footer(row).is_some())
        .is_none_or(|row| footer_row_is_whole(row, rows[lower_rule].trim().chars().count()));
    let plugin_note = footer
        .iter()
        .filter_map(|row| row.trim().strip_prefix('⚠'))
        .map(str::trim)
        .collect::<Vec<_>>()
        .join(" · ");
    let extras = footer_extras(footer);
    let input = rows[upper_rule + 1..lower_rule]
        .iter()
        .enumerate()
        .map(|(ix, row)| {
            if ix == 0 && !scrolled {
                row.trim_start()
                    .trim_start_matches(['❯', '!'])
                    .trim_start_matches([' ', '\u{a0}'])
            } else {
                row.strip_prefix("  ").unwrap_or(row)
            }
            .trim_end()
        })
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_string();
    let input = if is_input_placeholder(&input) {
        String::new()
    } else if first_input.starts_with('!') {
        // Shell mode, also with nothing typed yet: what the row holds runs
        // as a shell command, and reads as one sent from the box does.
        format!("!{input}")
    } else {
        input
    };
    // The row right above the input row is Claude's for notes at its right
    // end, such as "Ctrl+Y to paste deleted text" or "◉ xhigh · /effort";
    // it hides with the input row whether a note shows or not, so that the
    // screen doesn't move by a row when one comes or goes.
    let width = rows[upper_rule].chars().count();
    let note_row = upper_rule
        .checked_sub(1)
        .filter(|&ix| is_note_row(&rows[ix], width));
    let above_notes = note_row.unwrap_or(upper_rule);
    // The row stays in the conversation when a later turn goes on under
    // it, so only the conversation's last line counts, which a narrow tab
    // folds into rows that start with spaces.
    let waits_for_agents = rows[..above_notes]
        .iter()
        .rev()
        .skip_while(|row| row.trim().is_empty())
        .find(|row| row.trim().is_empty() || !row.starts_with(' '))
        .is_some_and(|row| is_agents_wait_row(row));
    Some(Screen::Prompt {
        rows: rows.len() - upper_rule,
        mode,
        working: spinning || interrupt_hint,
        footer_whole,
        waits_for_agents,
        plugin_note,
        extras,
        input,
        list_rows: end - footer_end,
        blank_above: (upper_rule - above_notes)
            + rows[..above_notes]
                .iter()
                .rev()
                .take_while(|row| row.trim().is_empty())
                .count(),
    })
}

/// Claude's row for notes above its input row: empty, or notes that end at
/// the right edge of a screen `width` columns wide, several of them sharing
/// the row at times.
fn is_note_row(row: &str, width: usize) -> bool {
    let indent = row.chars().take_while(|char| char.is_whitespace()).count();
    row.trim().is_empty() || (indent >= 8 && row.chars().count() + 4 >= width)
}

/// A row of Claude's input row: the first starts with `❯` (`!` in shell
/// mode), the rows after it are indented.
fn is_input_row(row: &str) -> bool {
    row.trim().is_empty() || row.starts_with("  ") || row.trim_start().starts_with(['❯', '!'])
}

/// The hint Claude shows in its empty input row, such as while a message is
/// queued.
fn is_input_placeholder(input: &str) -> bool {
    input.starts_with("Press up to edit queued messages")
        || input.starts_with("Press Enter to edit the selected message")
        || (input.starts_with("Try \"") && input.ends_with('"') && !input.contains('\n'))
}

/// The message is nothing but "!", with or without blanks and characters
/// that don't show around it: with a zero-width space behind the "!"
/// Claude's input row stayed in shell mode, and with one before it the
/// "!" stayed in the row, with nothing sent either way (Claude Code
/// 2.1.330 in a terminal outside Zed, 2026-11-23: U+00AD, U+200B to
/// U+200F, U+2060, U+2061, U+2064 and U+FEFF, each before and behind).
fn is_lone_bang(text: &str) -> bool {
    let unseen = |character: char| {
        character.is_whitespace()
            || character.is_control()
            || matches!(
                character,
                '\u{ad}' | '\u{200b}'..='\u{200f}' | '\u{2060}'..='\u{2064}' | '\u{feff}'
            )
    };
    text.chars().filter(|character| !unseen(*character)).eq("!".chars())
}

/// The ends by which Claude Code takes a pasted name for an image file's.
const IMAGE_EXTENSIONS: [&str; 5] = [".png", ".jpg", ".jpeg", ".gif", ".webp"];

/// The message is nothing but image files' paths, as "./pimg.png", two
/// whole paths with a blank between them, or one with blanks in its name
/// ("/tmp/…/Screenshot 2026-11-23 at 19.20.39.png", also between quotes
/// or with "\ " for each blank). It is the one kind of message the box
/// pastes with its image names whole (`paste_pieces`): Claude Code reads
/// the files, and shows "[Image #1]" with the image attached for a whole
/// path it can read ("/tmp/…/pimg.png" alone, and two such paths) and
/// the text for the others ("./pimg.png", "~/pimg.png"). It drops the
/// Enter that comes while it reads, so the message stays in its input
/// row and a second Enter sends it, which `submit` presses once a screen
/// shows the message, or nothing but "[Image #…]", in the row. Claude
/// Code 2.1.330 in a terminal outside Zed, 2026-11-23, each pasted with
/// its Enter in one write: with the Enter in a write of its own right
/// behind the paste it was dropped too, and written 2 ms or more behind
/// the paste (up to 500 ms) it sent the message, 3 times of 3 for four
/// forms, with a file that exists and with one that doesn't. The box
/// writes the two back to back; how often a link brings them to Claude
/// apart isn't known, and the usage record's `enter-again` tells each
/// second Enter.
///
/// The parts are Claude Code's own (`path_parts`): what a blank before a
/// path divides each line into, each without the pair of quotes around
/// it and the backslashes of escaped characters. Each has to end as an
/// image file's name, to begin as a path does ("/", "~", "./", "../")
/// and to hold no mention ("/tmp/…/a.png @/tmp/…/b.png" is one part
/// for Claude, and text); and a first word with no "/" behind its first
/// is a command's name ("/review shot.png"), which goes as a command.
/// Dividing at every blank, as this did for some hours on 2026-11-23,
/// took a lone path with a blank in its name for text, and Claude got
/// the path where the build before attached the image (5 forms in a
/// review, 2026-11-24). And a sentence written without blanks that ends
/// with a name, as "看这个文件a.png" or "看这个@/tmp/…/a.png", or a bare
/// "pimg.png", is no path: it is cut like any message and goes with its
/// first Enter, where it counted as one and went by the second until
/// that day.
/// Until 2026-11-23 this held for every message whose last paste ended as
/// an image file's name, as "look at pimg.png" and "what is this
/// @/tmp/…/a.png": those no longer reach Claude with a name it would read
/// (`paste_pieces`) and go with their first Enter.
fn names_images(message: &str) -> bool {
    let mut parts = message
        .lines()
        .flat_map(path_parts)
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .peekable();
    parts.peek().is_some()
        && parts.all(|part| {
            let part = ['"', '\'']
                .iter()
                .find_map(|quote| part.strip_prefix(*quote)?.strip_suffix(*quote))
                .unwrap_or(part);
            let mut path = String::new();
            let mut characters = part.chars();
            while let Some(character) = characters.next() {
                path.push(match character {
                    '\\' => characters.next().unwrap_or(character),
                    _ => character,
                });
            }
            let name = path.to_ascii_lowercase();
            // "/review shot.png": a command and what it takes.
            let command = path.split_once(' ').is_some_and(|(word, _)| {
                word.strip_prefix('/').is_some_and(|name| !name.contains('/'))
            });
            ["/", "~", "./", "../"].iter().any(|start| path.starts_with(start))
                && !command
                && !path.contains(" @")
                && IMAGE_EXTENSIONS.iter().any(|extension| name.ends_with(extension))
        })
}

/// The parts Claude Code 2.1.330 divides a pasted line into before it
/// looks for image files: at each blank before a path, which begins with
/// "/" or a drive ("C:\"), also behind an opening quote (its expression
/// `/ (?=["']?(?:\/|[A-Za-z]:\\))/`, read in its bundled script).
fn path_parts(line: &str) -> Vec<&str> {
    let begins_path = |rest: &str| {
        let rest = rest.strip_prefix(['"', '\'']).unwrap_or(rest);
        let mut characters = rest.chars();
        rest.starts_with('/')
            || (characters.next().is_some_and(|drive| drive.is_ascii_alphabetic())
                && characters.as_str().starts_with(":\\"))
    };
    let mut parts = Vec::new();
    let mut start = 0;
    for (ix, _) in line.match_indices(' ') {
        if line.get(ix + 1..).is_some_and(begins_path) {
            parts.push(&line[start..ix]);
            start = ix + 1;
        }
    }
    parts.push(&line[start..]);
    parts
}

/// Claude's input row, in the `prompt_rows` bottom rows of `rows`, has an
/// empty line at its end. The box writes a command as a paste, Escape,
/// which closes Claude's menu, and Enter, 150 ms apart (`MENU_KEY_GAP`).
/// When Escape and Enter reach Claude less than about that apart, it
/// reads them as Alt+Enter, a line break: the command stays in the input
/// row with an empty line under it, and its panel doesn't open; Enter once
/// more runs it (Claude Code 2.1.330 in a terminal outside Zed,
/// 2026-11-23: the two in one write, all three in one write, and 20 ms
/// apart; apart by 150 ms the panel of /effort opened).
fn ends_with_empty_line(rows: &[String], prompt_rows: usize) -> bool {
    let Some(upper_rule) = rows.len().checked_sub(prompt_rows) else {
        return false;
    };
    let Some(lower_rule) = rows.iter().rposition(|row| is_rule(row)) else {
        return false;
    };
    rows.get(upper_rule + 1..lower_rule).is_some_and(|input| {
        input.len() >= 2 && input.last().is_some_and(|row| row.trim().is_empty())
    })
}

/// Claude's input row (`input`, without its spaces) shows nothing but the
/// images Claude made of the paths the box pasted: "[Image #1] [Image #2]".
fn shows_only_images(input: &str) -> bool {
    let mut rest = input;
    let mut images = 0;
    while let Some(after) = rest.strip_prefix("[Image#") {
        let number = after.trim_start_matches(|character: char| character.is_ascii_digit());
        let Some(after) = number.strip_prefix(']').filter(|_| number.len() < after.len()) else {
            return false;
        };
        rest = after;
        images += 1;
    }
    images > 0 && rest.is_empty()
}

/// Claude's input row (`input`) shows the message the box pasted (`sent`),
/// both without their spaces. Claude shows only the end of a tall message,
/// and folds a long paste into "[Pasted text #1 +3 lines]". Other text is
/// not the box's, as what someone typed into Claude's input row meanwhile.
fn row_shows(input: &str, sent: &str) -> bool {
    !input.is_empty()
        && (input.ends_with(sent)
            || (input.chars().count() >= 40 && sent.ends_with(input))
            || input.contains("[Pastedtext#"))
}

/// Text without its spaces and line breaks, as Claude wraps rows its own way.
fn without_spaces(text: &str) -> String {
    text.chars().filter(|char| !char.is_whitespace()).collect()
}

/// How a mention reads for Claude Code: `@path`, `@"path with spaces"`,
/// with `#L5-6` for lines.
pub(crate) fn mention(path: &str, lines: Option<RangeInclusive<u32>>) -> String {
    let lines = match lines {
        Some(lines) if lines.start() == lines.end() => format!("#L{}", lines.start() + 1),
        Some(lines) => format!("#L{}-{}", lines.start() + 1, lines.end() + 1),
        None => String::new(),
    };
    if path.contains(char::is_whitespace) {
        format!("@\"{path}\"{lines}")
    } else {
        format!("@{path}{lines}")
    }
}

/// Where `token`, a file's mention, stands in `text`, but not as the start
/// of the longer mention of another file in the box (`tokens`), as the
/// mention of `config.yaml` in one of `config.yaml.bak`. Anything may follow
/// it otherwise, as a "，" or more text, which Chinese writes without a space.
fn whole_mentions<'a>(
    text: &'a str,
    token: &'a str,
    tokens: &'a [String],
) -> impl Iterator<Item = usize> + 'a {
    text.match_indices(token).map(|(start, _)| start).filter(move |&start| {
        !tokens.iter().any(|other| {
            other.len() > token.len()
                && other.starts_with(token)
                && text[start..].starts_with(other.as_str())
        })
    })
}

/// Replaces a file's mentions in the parts of a message that are the box's
/// own text (`true`), leaving the mentions made from links alone.
fn replace_in_own_text(parts: &mut [(String, bool)], token: &str, tokens: &[String], with: &str) {
    for (part, own) in parts {
        if *own {
            *part = replace_whole_mentions(part, token, tokens, with);
        }
    }
}

fn replace_whole_mentions(text: &str, token: &str, tokens: &[String], with: &str) -> String {
    let mut replaced = String::with_capacity(text.len());
    let mut from = 0;
    for start in whole_mentions(text, token, tokens).collect::<Vec<_>>() {
        replaced.push_str(&text[from..start]);
        replaced.push_str(with);
        from = start + token.len();
    }
    replaced.push_str(&text[from..]);
    replaced
}

/// A path as the session reads it: relative to the project's folder, where
/// Claude runs (a worktree of it has the same layout), with `/` on Windows.
fn session_path(abs_path: &Path, root: Option<&Path>, path_style: PathStyle) -> String {
    let path = root
        .and_then(|root| abs_path.strip_prefix(root).ok())
        .filter(|relative| !relative.as_os_str().is_empty())
        .unwrap_or(abs_path)
        .to_string_lossy()
        .into_owned();
    if path_style.is_windows() {
        path.replace('\\', "/")
    } else {
        path
    }
}

/// Text without the links of pasted images whose picture is gone, as
/// "[@Image](zed:///agent/pasted-image?name=Image)", and how many there were.
fn without_lost_images(text: &str) -> (String, usize) {
    let mut kept = String::new();
    let mut lost = 0;
    let mut rest = text;
    while let Some(start) = rest.find("](zed:///agent/pasted-image") {
        let Some(open) = rest[..start].rfind('[') else {
            break;
        };
        let Some(close) = rest[start..].find(')') else {
            break;
        };
        kept.push_str(&rest[..open]);
        rest = &rest[start + close + 1..];
        lost += 1;
    }
    kept.push_str(rest);
    (kept, lost)
}

/// The model on the row under "Claude Code v2.1.301" in Claude's banner,
/// such as "Opus 5.5 (1M context) with xhigh effort" or "Haiku 4.5 ·
/// Amazon Bedrock". A narrow tab puts the version on a row of its own, and
/// cuts or wraps a long name, which then doesn't count.
fn banner_model_name(rows: &[String]) -> Option<String> {
    let (title, column) = banner_title(rows)?;
    let text_at = |ix: usize| -> Option<String> {
        Some(
            rows.get(ix)?
                .chars()
                .skip(column)
                .collect::<String>()
                .trim()
                .to_string(),
        )
    };
    let mut model_row = title + 1;
    if !rows[title].contains("Claude Code v") && text_at(model_row)?.starts_with('v') {
        model_row += 1;
    }
    let text = text_at(model_row)?;
    let name = [" with ", " · "]
        .iter()
        .filter_map(|end| text.find(end))
        .min()
        .map_or(text.as_str(), |end| &text[..end])
        .trim();
    let cut = name.ends_with('…') || (name.contains('(') && !name.ends_with(')'));
    (!name.is_empty() && !cut).then(|| name.to_string())
}

/// The row and column of the title in Claude's banner.
fn banner_title(rows: &[String]) -> Option<(usize, usize)> {
    // The banner's picture sits left of its text, in characters that take
    // more bytes than the text's, so the column counts characters.
    // Left of the title only the picture's block characters, which tells
    // the banner from a line of the conversation that names Claude Code.
    let is_block = |char: char| ('\u{2580}'..='\u{259f}').contains(&char);
    let picture_left_of = |row: &str, column: usize| {
        row.chars()
            .take(column)
            .all(|char| char == ' ' || is_block(char))
    };
    let has_block = |row: &str, column: usize| row.chars().take(column).any(is_block);
    rows.iter().enumerate().find_map(|(ix, row)| {
        let column = row
            .char_indices()
            .position(|(byte, _)| row[byte..].starts_with("Claude Code"))?;
        let text: String = row.chars().skip(column).collect();
        let next = rows.get(ix + 1).map_or("", String::as_str);
        // A narrow tab wraps the banner's text onto more rows, and the
        // picture sits by their middle, a few rows under the title.
        let picture = picture_left_of(row, column)
            && picture_left_of(next, column)
            && rows[ix..rows.len().min(ix + 5)]
                .iter()
                .take_while(|row| picture_left_of(row, column))
                .any(|row| has_block(row, column));
        ((text.starts_with("Claude Code v") || text.trim_end() == "Claude Code") && picture)
            .then_some((ix, column))
    })
}

/// The model in Claude's answer to its picker, such as "Set model to Haiku
/// 4.5 for this session only".
fn picked_model_name(row: &str) -> Option<String> {
    let (_, rest) = row.split_once("Set model to ")?;
    let name = [" and saved", " for this session"]
        .iter()
        .filter_map(|end| rest.find(end))
        .min()
        .map_or(rest, |end| &rest[..end]);
    let name = name.trim();
    (!name.is_empty()).then(|| name.to_string())
}

/// The message as it goes into Claude's input row. With a mention at its
/// end, Claude's file list stays open and takes the Enter that follows, so
/// the message would stay unsent; a space after it closes the list.
fn for_claude_input(text: &str) -> String {
    // The first line of a message of several lines keeps its indentation,
    // which is part of what you wrote, as in code, and which Claude Code
    // keeps too ("    indented first\nsecond" pasted in a terminal outside
    // Zed is so in the transcript). Until 2026-11-21 the box cut it off.
    let text = text.trim_end();
    let first = text.find(|character: char| !character.is_whitespace()).unwrap_or(0);
    let text = if text[first..].contains('\n') {
        &text[text[..first].rfind('\n').map_or(0, |ix| ix + 1)..]
    } else {
        &text[first..]
    };
    let ends_with_mention = text.rfind('@').is_some_and(|at| {
        let after = &text[at + 1..];
        match after.strip_prefix('"') {
            Some(quoted) => quoted
                .find('"')
                .is_some_and(|close| !quoted[close..].contains(char::is_whitespace)),
            None => !after.contains(char::is_whitespace),
        }
    });
    if ends_with_mention {
        format!("{text} ")
    } else {
        text.to_string()
    }
}

/// The message in the pieces it is pasted in, one paste each, all written
/// at once. Claude Code folds a paste of more than about three lines or
/// 800 characters into "[Pasted text #1 +3 lines]" and gives the model a
/// `<pasted_content>` block in place of your words (the sweep of
/// 2026-11-21: 4 lines of 273 characters and one line of 1573 went so),
/// while what you type there in several lines reaches the model as text.
/// Pasted in pieces of at most two lines and 400 characters, 41 lines, one
/// line of 6000 characters and 2873 Chinese characters reached the model as
/// written, each within 0.2 s (Claude Code 2.1.330 in a terminal outside
/// Zed, 2026-11-21).
///
/// No piece holds an image file's extension whole: one ends two
/// characters before the end of each ".png", ".jpg", ".jpeg", ".gif" and
/// ".webp", in any case, whatever follows it. Claude Code 2.1.330's paste
/// handler (read in its bundled script, 2026-11-23) takes each line of a
/// paste, whole, or in the parts that a blank before a path ("/…",
/// "C:\…", also behind a quote) divides it into when each of them is a
/// path, and reads as a file every one that, without the blanks and the
/// pair of quotes around it and without the backslash before an escaped
/// character, matches `/\.(png|jpe?g|gif|webp)$/i`, whether the file
/// exists or not. A paste with such a line goes into Claude's input row
/// only when the read is over: the pastes written behind it get there
/// first, and the Enter that came meanwhile is dropped. On 2026-11-23
/// the owner's message of two pasted images and a line of text
/// ("hacker： @/tmp/…-0.png \nnormal usage: @/tmp/…-1.png \n\nadd these
/// images to that") stayed in the row so, its last line first, where the
/// box didn't know it as its own, and the tab took no message from then
/// on. Written that way in a terminal outside Zed, 10 of 11 shapes of
/// message stayed in the row; cut inside the extension, 11 of 11 went
/// with their Enter, as written, and so did they in a real Zed over SSH,
/// each in the transcript 0.2 s after the send. A mention is read when
/// the message is sent, so its image is attached as before: for a file of
/// 90 KB and one of 200 KB, and not for one of 300 KB or more, which is
/// Claude Code's own doing (a mention typed key by key in a terminal
/// outside Zed).
/// Whatever follows the extension: the limit of 400 characters can end a
/// piece right behind "shot.png" in "shot.png, and", which is the end of a
/// line for Claude. Not cut: a message of image files' paths alone
/// (`names_images`), which Claude shall read as files, and a name with a
/// backslash inside its extension ("shot.p\ng"), which nobody writes.
fn paste_pieces(text: &str) -> Vec<&str> {
    let lowercase = text.to_ascii_lowercase();
    let cuts_image_names = !names_images(text);
    let mut pieces = Vec::new();
    let (mut start, mut chars, mut lines) = (0, 0, 1);
    for (ix, character) in text.char_indices() {
        let in_image_name = cuts_image_names
            && lowercase.get(..ix + 2).is_some_and(|before| {
                IMAGE_EXTENSIONS.iter().any(|extension| before.ends_with(extension))
            });
        if chars >= PASTE_PIECE_CHARS
            || (character == '\n' && lines >= PASTE_PIECE_LINES)
            || in_image_name
        {
            pieces.push(&text[start..ix]);
            (start, chars, lines) = (ix, 0, 1);
        }
        if character == '\n' {
            lines += 1;
        }
        chars += 1;
    }
    if start < text.len() {
        pieces.push(&text[start..]);
    }
    pieces
}

/// Puts a space between a mention and text right before it, which Claude
/// would otherwise read as part of a word.
fn push_mention(text: &mut String, mention: &str) {
    if text
        .chars()
        .last()
        .is_some_and(|char| !char.is_whitespace())
    {
        text.push(' ');
    }
    text.push_str(mention);
}

/// How many images and files go with a message.
fn attachments(blocks: &[acp::ContentBlock], files: &[LocalFile]) -> usize {
    files.len()
        + blocks
            .iter()
            .filter(|block| {
                matches!(
                    block,
                    acp::ContentBlock::Image(_) | acp::ContentBlock::ResourceLink(_)
                )
            })
            .count()
}

/// A message out of the box: one that waits behind the message on its way,
/// or the preview's first message that goes again.
struct QueuedMessage {
    blocks: Vec<acp::ContentBlock>,
    files: Vec<LocalFile>,
    /// The box's text when it took the message, which its row shows.
    plain: String,
}

impl QueuedMessage {
    fn text(text: String) -> Self {
        Self {
            blocks: vec![acp::ContentBlock::Text(acp::TextContent::new(text.clone()))],
            files: Vec::new(),
            plain: text,
        }
    }
}

/// A file dropped or pasted from this machine into the box of an SSH
/// session, which goes to the host when the message is sent.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct LocalFile {
    path: PathBuf,
    /// The text that stands for it in the message.
    token: String,
}

#[derive(Serialize, Deserialize)]
struct Draft {
    blocks: Vec<acp::ContentBlock>,
    #[serde(default)]
    local_files: Vec<LocalFile>,
    /// The messages sent from the box, for Up and Down after a restart: an
    /// SSH session's transcript is read only at its end, which a long
    /// record can fill.
    #[serde(default)]
    sent: Vec<String>,
}

/// What the middle of the box's bottom row says in place of the model.
#[derive(Clone, PartialEq)]
struct Note {
    text: SharedString,
    /// The whole story, shown on hover.
    detail: Option<SharedString>,
    tone: Tone,
    action: Option<NoteAction>,
}

impl Note {
    fn plain(text: &'static str) -> Self {
        Self {
            text: text.into(),
            detail: None,
            tone: Tone::Muted,
            action: None,
        }
    }

    /// Claude asks something in the terminal, where you answer.
    fn asking(text: &'static str) -> Self {
        Self {
            tone: Tone::Warning,
            action: Some(NoteAction::Answer),
            ..Self::plain(text)
        }
    }

    fn detail(mut self, detail: &'static str) -> Self {
        self.detail = Some(detail.into());
        self
    }

    fn action(mut self, action: NoteAction) -> Self {
        self.action = Some(action);
        self
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tone {
    Muted,
    Warning,
    Error,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum NoteAction {
    /// Puts the keys in the terminal to answer Claude's question.
    Answer,
    /// Puts the keys in the terminal for something else Claude shows.
    UseTerminal,
    /// Puts the keys in the terminal, where Claude's input row then shows.
    ShowInput,
    /// Puts the keys back into the box.
    Back,
    /// Opens the session of an ended tab again.
    Reopen,
}

fn context_percent(used: u64, size: u64) -> u64 {
    if size == 0 {
        return 0;
    }
    ((used as f64 / size as f64) * 100.0).round().min(100.0) as u64
}

/// 850, 1.2k, 34k, 1M.
fn short_count(count: u64) -> String {
    match count {
        0..1_000 => count.to_string(),
        1_000..10_000 => format!("{:.1}k", count as f64 / 1_000.0),
        10_000..1_000_000 => format!("{}k", (count as f64 / 1_000.0).round()),
        _ if count.is_multiple_of(1_000_000) => format!("{}M", count / 1_000_000),
        _ => format!("{:.1}M", count as f64 / 1_000_000.0),
    }
}

/// "47s, 86 tokens out, 2 tok/s", as Claude counts a turn.
fn last_turn_text(turn: LastTurn) -> String {
    let seconds = (turn.duration_ms as f64 / 1000.0).round() as u64;
    let time = if seconds < 60 {
        format!("{seconds}s")
    } else {
        format!("{}m {:02}s", seconds / 60, seconds % 60)
    };
    let mut text = format!("{time}, {} tokens out", short_count(turn.output_tokens));
    if turn.duration_ms >= 1000 {
        let speed = turn.output_tokens as f64 / (turn.duration_ms as f64 / 1000.0);
        text.push_str(&format!(", {} tok/s", speed.round()));
    }
    text
}

/// How many of your last messages Copilot reads before the one you write.
const PREAMBLE_PROMPTS: usize = 10;
/// A longer message loses its middle in what Copilot reads.
const PREAMBLE_MESSAGE_CHARS: usize = 1000;
/// Python's quotes around a string of several lines.
const QUOTES: &str = "\"\"\"";

/// What Copilot reads around the message you write, which the box doesn't
/// show: a Python script that sends the message to Claude, after your last
/// messages and what Claude wrote last, in the order they came. Copilot
/// took a message alone for a question and went on with Claude's answer
/// ("Sure! Here's …"); in a string the script sends, it goes on with yours.
fn copilot_hidden_text(stats: &SessionStats) -> HiddenText {
    let prompts = &stats.prompts[stats.prompts.len().saturating_sub(PREAMBLE_PROMPTS)..];
    if prompts.is_empty() && stats.last_reply.is_none() {
        return HiddenText {
            before: format!(
                "import claude\n\n# The message I am sending to Claude, exactly as I type it.\nmessage = {QUOTES}"
            )
            .into(),
            after: format!("\n{QUOTES}\n\nclaude.send(message)\n").into(),
        };
    }
    let reply_at = prompts.len().saturating_sub(stats.prompts_after_reply);
    let mut before = String::from(
        "import claude\n\n# My last messages to Claude and its last reply.\nhistory = [\n",
    );
    let mut push = |who: &str, text: &str| {
        let text =
            without_middle(text.trim(), PREAMBLE_MESSAGE_CHARS).replace(QUOTES, "\\\"\\\"\\\"");
        before.push_str(&format!("    (\"{who}\", {QUOTES}{text}{QUOTES}),\n"));
    };
    for (ix, prompt) in prompts.iter().enumerate() {
        if ix == reply_at
            && let Some(reply) = &stats.last_reply
        {
            push("claude", reply);
        }
        push("me", prompt);
    }
    if reply_at == prompts.len()
        && let Some(reply) = &stats.last_reply
    {
        push("claude", reply);
    }
    before.push_str(&format!(
        "]\n\n# The message I am sending to Claude now, exactly as I type it.\nmessage = {QUOTES}"
    ));
    HiddenText {
        before: before.into(),
        after: format!("\n{QUOTES}\n\nclaude.send(history, message)\n").into(),
    }
}

/// `text` with its middle left out when it has more than `max_chars`.
fn without_middle(text: &str, max_chars: usize) -> String {
    let count = text.chars().count();
    if count <= max_chars {
        return text.to_string();
    }
    let keep = max_chars / 2;
    let start: String = text.chars().take(keep).collect();
    let end: String = text.chars().skip(count - keep).collect();
    format!("{start}\n…\n{end}")
}

/// What the sidebar tells a box about its tab.
pub(crate) struct InputContext {
    pub workspace: WeakEntity<Workspace>,
    pub project: Entity<Project>,
    pub terminal: Entity<Terminal>,
    pub terminal_view: WeakEntity<TerminalView>,
    pub store: Entity<ClaudeSessionStore>,
    /// The SSH host, `None` here.
    pub host: Option<String>,
    /// Where Claude runs.
    pub cwd: PathBuf,
    /// The preview of a session that doesn't run yet: its script reads the
    /// first message, and nothing of Claude's shows.
    pub preview: bool,
    /// The session the tab shows now; it changes with `/clear`.
    pub session_id: Rc<dyn Fn(&App) -> Option<String>>,
    /// The agent of that session, which decides how a message reaches it.
    pub agent: Rc<dyn Fn(&App) -> claude_sessions::Agent>,
    /// Opens the tab's session again, as a click on its row in the sidebar
    /// does.
    pub reopen: Rc<dyn Fn(&mut Window, &mut App)>,
}

pub(crate) struct ClaudeInput {
    context: InputContext,
    message_editor: Entity<MessageEditor>,
    session_capabilities: SharedSessionCapabilities,
    models: Vec<ClaudeModel>,
    /// Claude's list of commands and models came, or failed to.
    models_loaded: bool,
    /// The box's height with one line of text and nothing above it, which
    /// it keeps in the layout; it grows over the terminal from there, so
    /// that the terminal's size, and Claude's screen, stay as they are.
    rest_height: Option<Pixels>,
    /// The box's height in the last frame, with its lines then and the
    /// height of what showed above its text: the waiting messages and the
    /// thumbnails.
    measured_height: Rc<Cell<Option<(Pixels, u32, Pixels)>>>,
    screen: Screen,
    /// Whether Claude's input row showed since the tab opened.
    prompt_seen: bool,
    /// Claude's input row showed in this tab: before, a tab that attaches
    /// shows its shell for a moment, which isn't a Claude that ended.
    prompt_shown: bool,
    /// The most rows Claude's empty input row took with its footer, and the
    /// terminal's width then; see `set_clip`.
    most_rows: Cell<(usize, usize)>,
    /// When this tab last made the session take its size, and last asked
    /// the host for it, and the check of the screen that waits.
    size_claimed_at: Option<Instant>,
    size_asked_at: Option<Instant>,
    size_check: Option<(Instant, Task<()>)>,
    /// The terminal has the row less right now, see
    /// [`Self::give_session_this_size`].
    row_less: Rc<Cell<bool>>,
    /// See [`Self::recheck_size_later`].
    size_recheck: bool,
    settling: Option<(Screen, Task<()>)>,
    /// The focus went to the terminal because Claude showed something there.
    moved_focus: bool,
    last_edit: Option<Instant>,
    sending: Option<Task<()>>,
    /// The message on its way, out of the box so that what you type next is
    /// a new one; it comes back when sending fails or you cancel it.
    pending: Option<(Vec<acp::ContentBlock>, Vec<LocalFile>)>,
    /// Messages you sent while another one was on its way, in the order
    /// they go once it went, see [`Self::queue_message`].
    queued: Vec<QueuedMessage>,
    /// While you edit a waiting message in the box, the place in `queued`
    /// it goes back to on Enter; the queue doesn't go past that place
    /// meanwhile.
    editing_queued: Option<usize>,
    /// Waits for Claude to take the message the box just pasted before the
    /// next waiting one goes, see [`Self::send_next_queued_once_taken`].
    queue_waiter: Option<Task<()>>,
    /// What the box held when it took the pending message, see
    /// [`Self::draft_identity`].
    taken_text: String,
    /// The box's text when it took the message, see `SentMessage::text`.
    taken_plain: String,
    /// See [`Self::mode`].
    last_mode: Option<Mode>,
    /// Which of this tab's two places last had the keys, `box` or
    /// `terminal`, for the usage record, see [`Self::note_keys`].
    keys_at: Option<&'static str>,
    /// Why the box itself just moved the keys, and when.
    keys_why: Option<(&'static str, Instant)>,
    /// The usage record has the text Claude's input row holds now, see
    /// [`Self::note_text_in_claude_input`].
    claude_input_noted: bool,
    /// The draft changed since the box last saved it.
    draft_changed: Arc<AtomicBool>,
    /// The box changed its text itself, as when it emptied itself of a
    /// message another window's box sent or got its draft back: nothing to
    /// save.
    program_edit: bool,
    /// The keys that close Claude's menu after a command that haven't gone
    /// yet, see [`Self::submit`].
    menu_keys_left: Rc<Cell<u8>>,
    /// The terminal's rows and columns, and since when it has them.
    last_size: Option<((usize, usize), Instant)>,
    /// The tab watched the session another tab shows when the screen last
    /// changed, see [`Self::took_back_wait`].
    was_watching: bool,
    /// When the tab last stopped watching, as it took its session back.
    stopped_watching_at: Option<Instant>,
    /// Since when the screen is smaller than the terminal.
    smaller_since: Option<Instant>,
    /// The box made the session take this terminal's size instead of giving
    /// the keys to what Claude showed, which then takes them.
    focus_after_claim: bool,
    /// The box had Claude draw a screen it couldn't read once, see
    /// [`Self::claim_session_size`].
    redrew_unreadable: bool,
    /// When Claude's input row last turned into something else.
    left_prompt_at: Option<Instant>,
    /// Claude's input row turned into something else while you weren't in
    /// this tab, see [`Self::give_keys_to_unseen_question`].
    left_prompt_unseen: bool,
    /// The tab read a question since Claude's input row last showed, see
    /// `question_first_read` in [`Self::apply_screen`].
    question_came: bool,
    /// The keys were in this tab's terminal when they last left the tab,
    /// as at a question you were answering when you clicked another
    /// session's row, see [`Self::give_keys_back_to_question`].
    keys_left_in_terminal: bool,
    /// When the keys went to what Claude shows without an act of yours at
    /// it: it took them by itself, or an arrow or Enter in the empty box
    /// handed them over. You may not have read it yet, as with a dialog
    /// that opens under your hands, so for `QUESTION_GUARD` text typed
    /// into the terminal still goes into the box and brings the keys back
    /// with it, and for `ENTER_GUARD` an Enter goes nowhere; arrows go on,
    /// as they answer nothing. After that, or once the keys got there by
    /// an act of yours at the question (Ctrl+G, the Answer button, a click
    /// on the terminal or on the session's row), every key is the
    /// question's, as in Claude Code.
    ///
    /// Until 2026-11-21 the keys were the question's from the moment it
    /// took them (the second review of that day, Claude Code 2.1.330): a
    /// message begun 0.5 s or 1 s after a permission question showed lost
    /// its "2" to "2. Yes, and always allow access to …", and the command
    /// ran; two Enters 120 ms apart in the empty box, the first handing
    /// the keys over, confirmed "1. Yes", and "No, exit" at the folder
    /// trust check; Up in the empty box, pressed for the last message,
    /// handed the keys over, and the "1" of "1 more thing" picked
    /// "1. Yes".
    handed_at: Option<Instant>,
    /// You turned to the question yourself, as with a click on its
    /// session's row: the keys that go to it then are the question's at
    /// once.
    turned_to_question: bool,
    /// When you clicked the session's row in the sidebar, which shows that
    /// it asks, or picked it there with Enter: the tab then gets the keys
    /// by an act of yours at the question (`note_row_click`). A tab that
    /// comes to the front any other way, as with the tab switch keys, a
    /// click on its title, the switcher of Ctrl+Tab or its project coming
    /// forward, is a place you may type on in: until 2026-11-21 any tab
    /// that got the keys counted as you turning to its question, and
    /// after Ctrl+PageUp to a tab behind in which Claude asked, the "2" of
    /// a message begun 0.3 s later picked "2. Yes, and always allow
    /// access to …" (the third review of that day, Claude Code 2.1.330).
    row_clicked_at: Option<Instant>,
    /// A Down went to the question since the keys moved to it: you are
    /// picking in it, as Down has no use in an empty box at a question,
    /// and the Enter that follows is your answer at once (`ENTER_GUARD`
    /// holds only an Enter with no Down before it, as two Enters in a
    /// row). The owner answers so, Down and Enter quickly after reading;
    /// with the half second for every Enter, Down and Enter 0.2 s apart
    /// left the Enter unsent (the third review of 2026-11-21). Not after
    /// Up: it is the box's key for the last message, pressed with Enter
    /// to send that again, and at a question its cursor wraps to the last
    /// answer, which at the folder trust check is "Yes, I trust this
    /// folder" (Claude Code 2.1.330, in a terminal outside Zed).
    down_went: bool,
    /// The command sent last went to Claude at your Enter, not after it
    /// waited in the box for Claude to be done: only then is what it
    /// leads to a thing you opened, see [`Self::answers_command`].
    command_at_enter: bool,
    /// You moved through the menu of commands since you last typed.
    menu_picked: bool,
    /// When you last used the tab in a way that claims the session's size,
    /// see [`Self::claim_size_for_you`].
    user_claim_at: Option<Instant>,
    /// Presses Enter again when Claude kept the message in its input row,
    /// as it does for one that ends with an image's path.
    confirming: Task<()>,
    /// When the box, or an Escape typed into the terminal, last stopped
    /// Claude, which puts the interrupted message back into its input row.
    interrupted_at: Option<Instant>,
    /// Claude's list for going back shows, or showed a moment ago: when it
    /// last did, by the executor's clock, and what Claude's input row held
    /// before it, see [`Self::take_claude_input`].
    rewind_shown: Option<(Instant, String)>,
    /// When Up in the empty box went to Claude for the messages in its
    /// queue, by the executor's clock: what comes into Claude's input row
    /// right after is those messages.
    took_queued_at: Option<Instant>,
    /// The message the box pasted last may still be in Claude's input row,
    /// until Claude works on it, its input row is empty again, or the
    /// message came back into the box (`submit`).
    pasted_unconfirmed: bool,
    /// Claude's input row still shows the message the box pasted
    /// `CONFIRM_GIVES_UP` ago or longer: the bottom row says so while it
    /// does, see [`Self::submit`].
    still_in_row: bool,
    /// No screen has shown the message the box pasted last, neither in
    /// Claude's input row nor taken: the next message isn't pasted until
    /// one does, the tab's connection was made anew, or the screen Claude
    /// draws when the box asks for one shows its input row without it
    /// ([`UnshownPaste`], `REDRAW`). Before
    /// 2026-11-23 the next message went on after `CONFIRM_GIVES_UP`
    /// whatever the screen had shown: at 250 ms and 80 kbit/s (netem) a
    /// message of 120 lines took about 9 s to show in Claude's input row,
    /// the message sent 0.1 s behind it found the row half filled 5 s
    /// later and came back with "holds more text than it shows" (2 rounds
    /// of 3), or was pasted behind the long one, and the model got both
    /// as one message of 4247 characters (a review in a real Zed).
    pasted_unshown: bool,
    /// The message pasted last, without its spaces, until a screen showed
    /// it taken or Claude was stopped: while Claude's input row shows it,
    /// the next message waits ([`BeforeSend::Shown`]).
    last_pasted: String,
    /// That message is nothing but image files' paths
    /// ([`names_images`]), and Claude may show it as "[Image #1]".
    last_pasted_names_images: bool,
    /// When it was pasted, and when the terminal last got output, by the
    /// executor's clock.
    last_pasted_at: Option<Instant>,
    last_output_at: Option<Instant>,
    /// The next message goes without its Enter, which follows once a
    /// screen shows the message alone in Claude's input row: it goes
    /// behind a paste that no screen showed, on a screen the box took
    /// for newer than that paste (`REDRAW`). Over 150 ms and 200 kbit/s
    /// with the link's queue filled, output from before a kept paste
    /// came 15 to 20 s after it, behind the box's Ctrl+L: the box took
    /// it for Claude's answer, pasted the next message with its Enter
    /// into the row it saw empty, and Claude got "[Image #1]
    /// /…/nope-de1.png say only LK0a" as one message (`lagkept.py`,
    /// 2026-11-24, before this). The echo of the message itself is the
    /// one screen that is certainly newer than all the box wrote.
    enter_after_echo: bool,
    /// The message pasted last went so, and its Enter hasn't gone yet:
    /// Claude's input row shows it also when other text stands behind it.
    last_pasted_without_enter: bool,
    /// The box pasted a message `CONFIRM_GIVES_UP` ago and the terminal
    /// had shown nothing since, as over a connection that stalled; true
    /// once the tab's connection was made anew since. The bottom row says
    /// so until a sign of the message comes, the next message goes or
    /// Claude is stopped. Without it the box was empty and silent
    /// meanwhile, and a hurried user typed the message again (the second
    /// review, 2026-11-22, with all packets lost right after Enter).
    sent_unshown: Option<bool>,
    /// When the last stop took effect, by the executor's clock: the screen
    /// showed Claude at work and then idle, see `PUT_BACK_COMES`.
    stop_took_effect_at: Option<Instant>,
    /// When Claude's input row first showed again after its list for going
    /// back, holding what it held before the list: nothing came back.
    rewind_gone_at: Option<Instant>,
    /// When the keys came back to the box from this tab's terminal, by the
    /// executor's clock, and what Claude's input row held when they went
    /// there: what it holds since, you typed there yourself, see
    /// [`Self::take_claude_input`].
    keys_back: Option<(Instant, String)>,
    /// What Claude's input row held when the keys went to this tab's
    /// terminal.
    input_at_terminal: Option<String>,
    /// When what Claude's input row holds last changed, by the executor's
    /// clock.
    claude_input_changed_at: Option<Instant>,
    /// The text the box took out of Claude's input row last. While the row
    /// goes on showing it, as a hint of Claude's that no key clears would,
    /// it isn't taken again.
    last_taken: Option<String>,
    /// When an Escape in the box with text, at an idle Claude, said "Esc
    /// again to clear", by the executor's clock.
    clear_armed_at: Option<Instant>,
    /// When an Escape of the box last went to a panel or question to close
    /// it. The screen still shows it for a moment, and a second Escape in
    /// that time would reach the Claude behind it: on 2026-11-21, with
    /// /model's picker over Claude's work and text in the box, two
    /// Escapes 150 ms apart closed the picker and stopped Claude ("Kept
    /// model as Haiku 5.5", then "Interrupted"; the review of that day,
    /// Claude Code 2.1.330). The owner's own pairs are 146 to 325 ms
    /// apart.
    closed_at: Option<Instant>,
    /// When an Escape or Ctrl+C of the box last went to stop Claude, by
    /// the executor's clock, see [`Self::stopped_just_now`].
    stop_key_at: Option<Instant>,
    /// Since when the tab's screen is one the box can't read, by the
    /// executor's clock, see [`Self::shows_what_escape_closes`].
    unread_since: Option<Instant>,
    /// The message the box sent last was a command, which may complete
    /// with no turn, see [`Self::sent_turn_may_run`].
    sent_command: bool,
    /// Claude's screen showed work since the box's last send.
    worked_since_send: bool,
    /// Claude's screen showed work since the box's last send and then its
    /// idle input row again: that message's turn is over.
    sent_turn_over: bool,
    /// What the host said of the session when the box last sent a message,
    /// if it said idle.
    status_at_send: Option<(LiveStatus, Option<SystemTime>)>,
    /// The view a key of Claude's that the box just sent opens, as its
    /// transcript on Ctrl+O, and when the key went, by the executor's
    /// clock: that view takes the keys, see [`Self::shows_awaited_view`].
    awaited_view: Option<(ClaudeView, Instant)>,
    /// Claude's screen says "ctrl+b to run in background" this moment.
    offers_background: bool,
    /// The tab's script said by its title that it starts a session that
    /// didn't run (`remote::STARTING_TITLE`), and Claude's input row
    /// hasn't shown since, see [`Self::note`]. The script tells, as only
    /// it knows: until 2026-11-19 the sidebar told it from its list of
    /// running sessions at the click, which a host not read yet doesn't
    /// have (every first click on a session there after Zed started said
    /// "Starting Claude…" while the script only attached) and which is
    /// old while a project is disconnected (a session that had ended
    /// started with nothing said).
    starting: bool,
    /// Since when Claude's input row shows, see `claude_ready`.
    prompt_since: Option<Instant>,
    /// What the host said of the session's status when the screen last
    /// started to show Claude at work, see [`Self::working`].
    status_at_work: Option<(LiveStatus, Option<SystemTime>)>,
    /// The terminal's `ssh` ended as its connection dropped, and it starts
    /// again in this terminal once Zed is connected (`waits_to_respawn`):
    /// the screen until then is the one from before.
    terminal_waits: bool,
    /// When the terminal's `ssh` started again, see [`RESPAWN_SETTLE`].
    respawned_at: Option<Instant>,
    /// The `ssh` that started again has written nothing yet, as while it
    /// connects: the screen, also its input row, is the one from before,
    /// and a message pasted now would go into a terminal in line mode,
    /// which hands it on line by line. Until 2026-11-22 a message went
    /// 1.5 s after the start whatever the `ssh` had done, and over a link
    /// with 700 ms of delay Claude got a message of two lines as two
    /// messages once the terminal no longer kept the old program's
    /// brackets around pasted text (`Terminal::respawn`).
    respawn_silent: bool,
    /// When the box last pasted a message into Claude's input row, where it
    /// shows until Claude takes it.
    submitted_at: Option<Instant>,
    /// The preview's first message went, which starts Claude; later ones
    /// wait for Claude's input row.
    preview_sent: bool,
    /// The message the preview got, and whether the preview said it opens a
    /// background session instead, which doesn't take it.
    preview_message: Option<String>,
    resend_preview_message: Option<String>,
    /// The preview's script gave `preview_message` to a Claude it started
    /// (`PREVIEW_SENT_TITLE`), so it is no draft any more (it still goes
    /// again when the preview says so).
    preview_read: bool,
    /// Waits for the preview to take its message, see `PREVIEW_READ_TIMEOUT`.
    preview_check: Task<()>,
    /// How often the terminal drew, and how often it had when the Enter of
    /// the last command went: a message after it waits for a screen drawn
    /// since.
    wakeups: u64,
    /// Until Claude takes the command, see `note_command_taken`.
    command_entered_at: Option<u64>,
    command_text: String,
    /// When Claude took the last command: what it leads to, as /exit's
    /// list of sessions, can still come, and a message sent meanwhile waits
    /// for the screen to settle (`COMMAND_SETTLE`).
    command_taken_at: Option<Instant>,
    /// A program other than the local tab's shell was in front once, as
    /// the script typed into it, see `shell_in_front`.
    preview_script_seen: Cell<bool>,
    /// The screen is Claude's list of sessions, which is `Screen::Other`.
    session_list: bool,
    send_note: Option<Note>,
    /// While a message waits for an image pasted right before Enter, the
    /// keys you type, which start the next message once this one is taken.
    held_keys: Option<String>,
    /// When the message started waiting for its image or files.
    held_since: Option<Instant>,
    /// The send of another window's box of the session this box last
    /// looked at, see `drop_message_sent_elsewhere`.
    seen_sent_at: Option<Instant>,
    created_at: Instant,
    /// A connection dialog over the box's project holds the keys, see
    /// `render`.
    input_held_by_dialog: bool,
    /// How many of the keys clearing Claude's input row are still to go.
    clear_keys_left: Rc<Cell<usize>>,
    /// A message about what the box just did, such as a send that failed,
    /// shown for a few seconds in its bottom row; a toast in the corner
    /// would cover the box's button.
    flash: Option<SharedString>,
    clear_flash: Task<()>,
    /// Shows a covered preview tab, see `uncover_once_drawn`.
    uncover: Task<()>,
    /// The draft the box got back when it opened, see [`Self::holds_text`].
    restored_text: Option<String>,
    /// A held message that Escape put back into the box; the next Escape
    /// stops Claude.
    kept_text: Option<String>,
    /// The Escape for a message Claude doesn't show work on yet went.
    escaped_after_send: bool,
    /// Messages sent from this box since it opened, oldest first.
    sent: Vec<String>,
    history: Option<(usize, String)>,
    thumbnails: HashMap<CreaseId, Arc<Image>>,
    local_files: Vec<LocalFile>,
    /// Local files whose mention went from the message, which an undo or a
    /// paste of the cut text brings back.
    removed_files: Vec<LocalFile>,
    restored: bool,
    /// The model picked in Claude's picker, with the model the transcript
    /// named then; it shows until the transcript names another.
    picked_model: Option<(SharedString, Option<String>)>,
    /// Claude's model picker was opened from the box.
    picking_model: bool,
    save_draft: Task<()>,
    _subscriptions: Vec<Subscription>,
}

impl ClaudeInput {
    /// Puts a box below the terminal of `context` and returns it.
    pub(crate) fn attach(
        context: InputContext,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<Entity<Self>> {
        let terminal_view = context.terminal_view.upgrade()?;
        let input = cx.new(|cx| Self::new(context, window, cx));
        // The box checks that it has the keys in the window of the key, also
        // after its tab moved to another window.
        let interceptor = cx.intercept_keystrokes({
            let input = input.downgrade();
            move |event, window, cx| {
                input
                    .update(cx, |input, cx| input.held_keystroke(event, window, cx))
                    .ok();
            }
        });
        input.update(cx, |input, _| input._subscriptions.push(interceptor));
        let focus_handle = input.read(cx).message_editor.focus_handle(cx);
        // Files dropped on the tab go into the box, which takes the keys
        // after them; the terminal gets them while a shell is in front, as
        // it gets what you type then.
        let on_drop: Rc<dyn Fn(DroppedFiles, &mut Window, &mut App) -> bool> = Rc::new({
            let input = input.downgrade();
            move |files, window, cx| {
                let Some(input) = input.upgrade() else {
                    return false;
                };
                if input.read(cx).shell_in_front(cx) {
                    return false;
                }
                window.defer(cx, move |window, cx| {
                    // A drop on a window that isn't the key one, as from the
                    // Finder, makes it key, so the keys after it come here.
                    window.activate_window();
                    input.update(cx, |input, cx| {
                        input.used("drop-files", Via::Drag, cx);
                        match files {
                            DroppedFiles::Local(paths) => input.add_files(paths, window, cx),
                            DroppedFiles::Project(paths) => {
                                input.add_project_files(paths, window, cx)
                            }
                        }
                        input.message_editor.focus_handle(cx).focus(window, cx);
                    });
                });
                true
            }
        });
        let terminal_had_focus = terminal_view.read(cx).terminal_is_focused(window);
        // A preview's own input row and hint are known before its script
        // draws them, which it does once the tab has its size with the box:
        // the terminal gets that size at once, and the script draws once.
        let preview_rows = input.read(cx).context.preview.then(|| {
            let columns = input
                .read(cx)
                .context
                .terminal
                .read(cx)
                .last_content()
                .terminal_bounds
                .num_columns();
            crate::preview::input_rows(columns)
        });
        // What you type or paste into the terminal while the input row it
        // would go to is hidden under the box goes into the box, where you
        // see it. This runs while the terminal view is updated, so it reads
        // only the box and the terminal.
        let on_text: Rc<dyn Fn(&str, &mut Window, &mut App) -> bool> = Rc::new({
            let input = input.downgrade();
            move |text, window, cx| {
                let Some(input) = input.upgrade() else {
                    return false;
                };
                // While a connection prompt of the window holds the keys, as
                // an input method types into the terminal in the moment
                // before the prompt takes the focus back: it is likely the
                // password, which goes neither to the box nor to Claude.
                if remote_connection::prompt_holding_keys(window, cx).is_some() {
                    return true;
                }
                if !input.read(cx).takes_terminal_text(cx) {
                    return false;
                }
                let text = text.to_string();
                window.defer(cx, move |window, cx| {
                    input.update(cx, |input, cx| input.type_from_terminal(&text, window, cx));
                });
                true
            }
        });
        let on_key: Rc<dyn Fn(&gpui::Keystroke, &mut Window, &mut App)> = Rc::new({
            let input = input.downgrade();
            move |keystroke, window, cx| {
                let modifiers = keystroke.modifiers;
                // Both stop Claude while it works.
                let escape = keystroke.key == "escape" && !modifiers.modified();
                let ctrl_c = keystroke.key == "c"
                    && modifiers.control
                    && !modifiers.platform
                    && !modifiers.alt
                    && !modifiers.shift;
                let enter = keystroke.key == "enter" && !modifiers.modified();
                if !escape && !ctrl_c && !enter {
                    return;
                }
                let Some(input) = input.upgrade() else {
                    return;
                };
                window.defer(cx, move |window, cx| {
                    input.update(cx, |input, cx| {
                        if enter {
                            input.enter_in_terminal(cx)
                        } else {
                            input.stop_key_in_terminal(window, cx)
                        }
                    });
                });
            }
        });
        // In the moment after what Claude shows took the keys without an
        // act of yours at it (`handed_at`): an Enter goes nowhere, and an
        // arrow goes to Claude from here, as a key the terminal view sends
        // itself ends its asking the box about text.
        let before_key: Rc<dyn Fn(&gpui::Keystroke, &mut Window, &mut App) -> bool> = Rc::new({
            let input = input.downgrade();
            move |keystroke, window, cx| {
                let Some(input) = input.upgrade() else {
                    return false;
                };
                if keystroke.modifiers.modified() {
                    return false;
                }
                let Some(since) = input.read(cx).guarded_since(cx) else {
                    return false;
                };
                match keystroke.key.as_str() {
                    "enter" if since < ENTER_GUARD && !input.read(cx).down_went => {
                        window.defer(cx, move |_, cx| {
                            input.update(cx, |input, cx| {
                                input.hint(
                                    "enter",
                                    "Claude asks above: Enter again answers it",
                                    cx,
                                )
                            });
                        });
                        true
                    }
                    "up" | "down" | "left" | "right" => {
                        let terminal = input.read(cx).context.terminal.clone();
                        terminal.update(cx, |terminal, _| terminal.try_keystroke(keystroke, false));
                        if keystroke.key == "down" {
                            input.update(cx, |input, _| input.down_went = true);
                        }
                        true
                    }
                    _ => false,
                }
            }
        });
        // A click on the terminal while what you type there would go into
        // the box anyway leaves the keys in the box, or brings them there:
        // you click the terminal to select text, and had to click the box
        // again to go on typing. On the Mac mini from 2026-11-19 to
        // 2026-11-26 the owner clicked into a Claude tab's terminal 123
        // times and clicked back into the box after 109 of them, on the
        // MacBook Pro 103 and 96 times in two days; typing in the terminal,
        // which goes into the box too, was how the keys came back 1 and 3
        // times. This runs from the terminal's mouse handler.
        let on_click: Rc<dyn Fn(&mut Window, &mut App) -> bool> = Rc::new({
            let input = input.downgrade();
            move |window, cx| {
                let Some(input) = input.upgrade() else {
                    return false;
                };
                if !input.read(cx).takes_terminal_text(cx) {
                    return false;
                }
                window.defer(cx, move |_, cx| {
                    input.update(cx, |input, cx| input.used("click-terminal", Via::Pointer, cx));
                });
                true
            }
        });
        terminal_view.update(cx, |view, cx| {
            view.set_input_area(
                Some(InputArea {
                    view: input.clone().into(),
                    focus_handle: focus_handle.clone(),
                    on_drop,
                    on_text: Some(on_text),
                    on_key: Some(on_key),
                    before_key: Some(before_key),
                    on_click: Some(on_click),
                }),
                cx,
            );
            if let Some(rows) = preview_rows.filter(|rows| *rows <= MAX_HIDDEN_ROWS * 2)
                && view.bottom_clip().extra_rows == 0
            {
                view.set_bottom_clip(
                    BottomClip {
                        extra_rows: rows,
                        hidden_rows: rows,
                    },
                    cx,
                );
            }
        });
        // Zed may have focused the terminal before the box was there, such as
        // when it brings the tab back after a restart; the keys belong here.
        if terminal_had_focus {
            focus_handle.focus(window, cx);
        }
        // The screen may show Claude's input row already.
        input.update(cx, |input, cx| input.screen_changed(window, cx));
        Some(input)
    }

    fn new(context: InputContext, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let session_capabilities: SharedSessionCapabilities =
            Arc::new(RwLock::new(SessionCapabilities::new(
                acp::PromptCapabilities::new().image(true),
                Vec::new(),
                Vec::new(),
            )));
        let placeholder = if context.preview {
            PREVIEW_PLACEHOLDER.to_string()
        } else {
            placeholder_for((context.agent)(cx))
        };
        let message_editor = cx.new(|cx| {
            MessageEditor::new_with_edit_predictions(
                context.workspace.clone(),
                context.project.downgrade(),
                session_capabilities.clone(),
                AgentId::new("claude-code"),
                &placeholder,
                EditorMode::Full {
                    scale_ui_elements_with_buffer_font_size: false,
                    show_active_line_background: false,
                    sizing_behavior: SizingBehavior::ExcludeOverscrollMargin,
                },
                window,
                cx,
            )
        });
        message_editor.update(cx, |message_editor, cx| {
            message_editor.editor().update(cx, |editor, cx| {
                editor.set_show_gutter(false, cx);
                editor.set_show_wrap_guides(false, cx);
                editor.disable_scrollbars_and_minimap(window, cx);
                // The "Tab Accept" marker covers the text in a box this
                // small. The command menu opens above the text, as one below
                // it, with its edit prediction strip, would cover the box's
                // bottom row when the box isn't at the bottom of the window.
                editor.set_show_tab_accept_marker(false);
                editor.set_context_menu_options(editor::ContextMenuOptions {
                    min_entries_visible: 12,
                    max_entries_visible: 12,
                    placement: Some(editor::ContextMenuPlacement::Above),
                });
            });
        });

        let mut subscriptions = vec![
            cx.subscribe_in(&message_editor, window, Self::on_message_editor_event),
            // An idle Claude draws nothing, so coming back to the tab, or to
            // this window from another Mac's, checks the session's size.
            cx.on_focus_in(
                &message_editor.focus_handle(cx),
                window,
                |this, window, cx| {
                    // By you, with Ctrl+G, a click or a letter typed into
                    // the terminal, not by the box itself, as when Claude's
                    // input row is back after a question: what shows in
                    // the row then, you didn't type there.
                    let from_terminal = this.keys_at == Some("terminal")
                        && !this.keys_why.as_ref().is_some_and(|(why, at)| {
                            matches!(*why, "input-row-back" | "box-took-back")
                                && at.elapsed() < Duration::from_secs(1)
                        });
                    this.note_keys("box", window, cx);
                    // The keys the box gave the terminal came back, by you
                    // or by the box: where they go next is yours.
                    this.moved_focus = false;
                    // What you left in Claude's own input row, after Ctrl+G
                    // or a click on the terminal, is out of view again.
                    // Not in a tab that watches, or watched when the keys
                    // left: it can't read Claude's input row, and what it
                    // finds there once it shows the session is not yours.
                    if from_terminal
                        && !this.watches(cx)
                        && let Some(before) = this.input_at_terminal.take()
                    {
                        this.keys_back = Some((cx.background_executor().now(), before));
                    }
                    this.take_claude_input(window, cx);
                    let now = cx.background_executor().now();
                    let by_row = this.row_clicked_at.take().is_some_and(|clicked| {
                        now.saturating_duration_since(clicked) < Duration::from_secs(1)
                    });
                    this.give_keys_to_unseen_question(by_row, window, cx);
                    // Once the terminal's own focus listener ran, which
                    // tells whether the keys come from it.
                    cx.defer_in(window, move |this, window, cx| {
                        this.give_keys_back_to_question(by_row, window, cx)
                    });
                    this.claim_size_for_you(window, cx)
                },
            ),
            cx.observe_window_activation(window, |this, window, cx| {
                if !window.is_window_active() {
                    return;
                }
                this.give_keys_to_unseen_question(false, window, cx);
                this.claim_size_for_you(window, cx)
            }),
            cx.subscribe_in(
                &context.terminal,
                window,
                |this, _, event: &TerminalEvent, window, cx| {
                    if matches!(event, TerminalEvent::Wakeup) {
                        this.wakeups += 1;
                        this.last_output_at = Some(cx.background_executor().now());
                        if this.respawn_silent
                            && !this.context.terminal.read(cx).silent_since_respawn()
                        {
                            // The first output of the `ssh` that started
                            // again: Claude's input row counts from here,
                            // also when it is drawn as it was (a screen
                            // read as the one before counts for nothing
                            // new, see `screen_changed`).
                            this.respawn_silent = false;
                            this.prompt_since = None;
                            this.screen = Screen::Other;
                            // What this screen shows is newer than
                            // anything pasted into the connection before.
                            this.pasted_unshown = false;
                        }
                        this.still_in_row_now(cx);
                        this.note_command_taken(cx);
                        this.screen_changed(window, cx);
                    }
                    // The same rows read otherwise once the tab watches, or
                    // shows the session again (`read_tab_screen`).
                    if matches!(event, TerminalEvent::BreadcrumbsChanged) {
                        if this.script_starts_claude(cx) && !this.starting {
                            this.starting = true;
                            cx.notify();
                        }
                        this.screen_changed(window, cx);
                    }
                },
            ),
            cx.observe(&context.store, |this, _, cx| {
                this.update_copilot_hidden_text(cx);
                cx.notify()
            }),
            cx.observe(&context.terminal, |this, terminal, cx| {
                let waits = terminal.read(cx).waits_to_respawn();
                if waits != this.terminal_waits {
                    this.terminal_waits = waits;
                    if waits {
                        // What the box pasted into the old connection and
                        // Claude hasn't shown may be lost with it.
                        if let Some(dropped) = &mut this.sent_unshown {
                            *dropped = true;
                        }
                        // The input row counts again only once Claude drew
                        // it after the `ssh` started again.
                        this.prompt_since = None;
                        this.screen = Screen::Other;
                    } else {
                        this.respawned_at = Some(cx.background_executor().now());
                        this.respawn_silent = terminal.read(cx).silent_since_respawn();
                    }
                    cx.notify();
                }
            }),
        ];
        if let Some(view) = context.terminal_view.upgrade() {
            subscriptions.push(cx.observe(&view, |_, _, cx| cx.notify()));
            // You went to what Claude shows yourself.
            subscriptions.push(cx.on_focus_in(
                &view.read(cx).terminal_focus_handle(),
                window,
                |this, window, cx| {
                    if this.keys_at != Some("terminal") {
                        this.input_at_terminal =
                            (!this.watches(cx)).then(|| this.claude_input().to_string());
                    }
                    this.note_keys("terminal", window, cx);
                    this.left_prompt_unseen = false;
                    this.keys_left_in_terminal = false;
                },
            ));
            // Where the keys went from the terminal: to this tab's box, as
            // with Ctrl+G, or out of the tab.
            subscriptions.push(cx.on_focus_out(
                &view.read(cx).terminal_focus_handle(),
                window,
                |this, _, window, cx| {
                    this.keys_left_in_terminal = !this
                        .message_editor
                        .focus_handle(cx)
                        .contains_focused(window, cx);
                    this.handed_at = None;
                },
            ));
        }
        // What you typed in the last second before the tab closed or Zed
        // quit, see `saves_on_close`.
        subscriptions.push(cx.on_release(|this, cx| {
            if this.saves_on_close(cx) {
                this.save_draft_now(cx).detach_and_log_err(cx)
            }
        }));
        subscriptions.push(
            cx.observe_global_in::<SentMessages>(window, |this, window, cx| {
                this.drop_message_sent_elsewhere(window, cx)
            }),
        );
        subscriptions.push(cx.on_app_quit(|this, cx| {
            let save = if this.saves_on_close(cx) {
                this.save_draft_now(cx)
            } else {
                Task::ready(Ok(()))
            };
            async move {
                save.await.log_err();
            }
        }));

        // A tab that attaches to a session that already runs has a Claude
        // that started long ago, whatever it shows: a question is a real one,
        // not the folder trust check of a Claude starting.
        let created_at = cx.background_executor().now();
        let attaches_running_session = !context.preview
            && (context.session_id)(cx)
                .is_some_and(|session_id| context.store.read(cx).live(&session_id).is_some());
        let starting =
            context.terminal.read(cx).breadcrumb_text.trim() == crate::remote::STARTING_TITLE;
        let mut this = Self {
            context,
            message_editor,
            session_capabilities,
            models: Vec::new(),
            models_loaded: false,
            rest_height: None,
            measured_height: Rc::default(),
            screen: Screen::Other,
            prompt_seen: attaches_running_session,
            prompt_shown: false,
            most_rows: Cell::new((0, 0)),
            size_claimed_at: None,
            row_less: Rc::default(),
            size_recheck: false,
            // A tab that just attached gave the session its size, which the
            // host may not tell yet.
            size_asked_at: Some(created_at),
            size_check: None,
            settling: None,
            moved_focus: false,
            last_edit: None,
            sending: None,
            pending: None,
            queued: Vec::new(),
            editing_queued: None,
            queue_waiter: None,
            confirming: Task::ready(()),
            interrupted_at: None,
            rewind_shown: None,
            took_queued_at: None,
            pasted_unconfirmed: false,
            still_in_row: false,
            pasted_unshown: false,
            last_pasted: String::new(),
            last_pasted_names_images: false,
            last_pasted_at: None,
            last_output_at: None,
            enter_after_echo: false,
            last_pasted_without_enter: false,
            sent_unshown: None,
            stop_took_effect_at: None,
            rewind_gone_at: None,
            keys_back: None,
            input_at_terminal: None,
            claude_input_changed_at: None,
            last_taken: None,
            clear_armed_at: None,
            closed_at: None,
            stop_key_at: None,
            unread_since: Some(cx.background_executor().now()),
            sent_command: false,
            worked_since_send: false,
            sent_turn_over: false,
            status_at_send: None,
            awaited_view: None,
            offers_background: false,
            starting,
            prompt_since: None,
            status_at_work: None,
            terminal_waits: false,
            respawned_at: None,
            respawn_silent: false,
            submitted_at: None,
            preview_sent: false,
            preview_message: None,
            resend_preview_message: None,
            preview_read: false,
            preview_check: Task::ready(()),
            wakeups: 0,
            command_entered_at: None,
            command_text: String::new(),
            command_taken_at: None,
            preview_script_seen: Cell::new(false),
            session_list: false,
            send_note: None,
            held_keys: None,
            held_since: None,
            seen_sent_at: None,
            created_at: Instant::now(),
            input_held_by_dialog: false,
            clear_keys_left: Rc::default(),
            flash: None,
            clear_flash: Task::ready(()),
            uncover: Task::ready(()),
            restored_text: None,
            kept_text: None,
            taken_text: String::new(),
            taken_plain: String::new(),
            last_mode: None,
            keys_at: None,
            keys_why: None,
            claude_input_noted: false,
            draft_changed: Arc::default(),
            program_edit: false,
            menu_keys_left: Rc::default(),
            last_size: None,
            was_watching: false,
            stopped_watching_at: None,
            smaller_since: None,
            focus_after_claim: false,
            redrew_unreadable: false,
            left_prompt_at: None,
            left_prompt_unseen: false,
            question_came: false,
            keys_left_in_terminal: false,
            handed_at: None,
            turned_to_question: false,
            row_clicked_at: None,
            down_went: false,
            command_at_enter: false,
            menu_picked: false,
            user_claim_at: None,
            escaped_after_send: false,
            sent: Vec::new(),
            history: None,
            thumbnails: HashMap::default(),
            local_files: Vec::new(),
            removed_files: Vec::new(),
            restored: false,
            picked_model: None,
            picking_model: false,
            save_draft: Task::ready(()),
            _subscriptions: subscriptions,
        };
        this.load_commands(cx);
        this.restore_draft(window, cx);
        this.update_copilot_hidden_text(cx);
        this
    }

    /// Lets Copilot read the message as one a script sends to Claude, after
    /// the conversation it continues, which the box doesn't show.
    fn update_copilot_hidden_text(&mut self, cx: &mut Context<Self>) {
        let Some(copilot) = copilot::GlobalCopilotAuth::try_global(cx).map(|auth| auth.0.clone())
        else {
            return;
        };
        let Some(buffer) = self
            .message_editor
            .read(cx)
            .editor()
            .read(cx)
            .buffer()
            .read(cx)
            .as_singleton()
        else {
            return;
        };
        let hidden = (self.context.session_id)(cx)
            .and_then(|id| {
                let store = self.context.store.read(cx);
                let session = store.sessions().iter().find(|session| session.id == id)?;
                Some(copilot_hidden_text(&session.stats))
            })
            .unwrap_or_else(|| copilot_hidden_text(&SessionStats::default()));
        copilot.update(cx, |copilot, _| copilot.set_hidden_text(&buffer, hidden));
    }

    fn load_commands(&mut self, cx: &mut Context<Self>) {
        if self.context.preview {
            return;
        }
        // An agent with an extension tells its commands itself, once it runs.
        if (self.context.agent)(cx).channel() == claude_sessions::Channel::Extension {
            cx.spawn(async move |this, cx| {
                for _ in 0..120 {
                    let set = this.update(cx, |this, cx| {
                        let Some(reported) = this.reported(cx) else {
                            return false;
                        };
                        let commands = reported
                            .commands
                            .iter()
                            .filter(|command| command.source != "pi")
                            .map(|command| {
                                acp::AvailableCommand::new(
                                    command.name.clone(),
                                    command.description.clone(),
                                )
                            })
                            .collect();
                        this.session_capabilities
                            .write()
                            .set_available_commands(commands);
                        this.models_loaded = true;
                        cx.notify();
                        true
                    })?;
                    if set {
                        break;
                    }
                    cx.background_executor().timer(Duration::from_secs(1)).await;
                }
                anyhow::Ok(())
            })
            .detach_and_log_err(cx);
            return;
        }
        let task = commands::commands_for(
            self.context.host.clone(),
            self.context.cwd.clone(),
            self.context.workspace.clone(),
            cx,
        );
        cx.spawn(async move |this, cx| {
            let commands = task.await;
            // A tab closed before the list came has no box left, which is
            // no error.
            this.update(cx, |this, cx| {
                this.session_capabilities
                    .write()
                    .set_available_commands(commands.commands.clone());
                this.models = commands.models.clone();
                this.models_loaded = true;
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    // --- What the screen shows -------------------------------------------

    fn screen_changed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let now = cx.background_executor().now();
        let size = self.terminal_size(cx);
        if self.last_size.is_none_or(|(last, _)| last != size) {
            log::debug!(
                "claude tab {:?} has {size:?}, was {:?}",
                self.context.terminal.entity_id(),
                self.last_size.map(|(last, _)| last)
            );
            self.last_size = Some((size, now));
        }
        let watching = self.watches(cx);
        if self.was_watching && !watching {
            self.stopped_watching_at = Some(now);
            // The tab couldn't read Claude's input row while it watched:
            // what it finds there now is of unknown origin, and stays
            // (`take_claude_input`). On 2026-11-22, with "left in the row
            // by the second Mac" there, a tab that took the session over
            // as you typed in its box counted that text as typed in its
            // own terminal, as the row had read as empty when the keys
            // left, and cleared it before you pressed Enter (the second
            // review).
            self.keys_back = None;
            self.input_at_terminal = None;
        }
        self.was_watching = watching;
        let rows = screen_rows(self.context.terminal.read(cx));
        if self.context.preview {
            self.uncover_once_drawn(&rows, cx);
        }
        let offers_background = rows
            .iter()
            .any(|row| row.contains("ctrl+b to run in background"));
        if offers_background != self.offers_background {
            self.offers_background = offers_background;
            cx.notify();
        }
        if shows_rewind(&rows) || shows_history_search(&rows) {
            let before = match self.rewind_shown.take() {
                Some((_, before)) => before,
                None => self.claude_input().to_string(),
            };
            self.rewind_shown = Some((now, before));
            self.rewind_gone_at = None;
        }
        // The box gave the keys to what showed in the terminal, and Claude's
        // list of sessions came after it, as after `claude stop` elsewhere:
        // what you type there starts a new session. Both read as the same
        // screen, which doesn't settle again.
        if self.moved_focus && is_session_list(&rows) {
            self.moved_focus = false;
            self.focus_box_from_terminal(window, cx);
        }
        if self.shows_smaller_screen(&rows) {
            if self.smaller_since.is_none() {
                self.smaller_since = Some(now);
            }
            self.check_size_after(SIZE_CLAIM_DELAY, window, cx);
        } else {
            self.smaller_since = None;
        }
        // The preview's note shows for a moment only, before `claude attach`
        // covers the screen, and can wrap onto a second row. The script
        // prints it under its input row; the conversation above can have
        // the words too, as one about this sidebar.
        if self.context.preview && self.preview_message.is_some() {
            let text = below_preview_input(&rows)
                .iter()
                .map(|row| row.trim())
                .collect::<Vec<_>>()
                .join(" ");
            if text.contains(PREVIEW_ATTACH_NOTE) {
                self.resend_preview_message = self.preview_message.take();
                // It is the draft again until it went.
                self.save_draft_now(cx).detach_and_log_err(cx);
            }
        }
        let mut screen = self.read_tab_screen(&rows, cx);
        // Only as the screen starts to show work: the host's status then
        // is the one from before it. Taken with every screen that showed
        // work (for some hours on 2026-11-19), the status of a turn's end
        // that came before the screen's last spinner row counted as from
        // before the work too, and Claude read as working until the next
        // turn (found by reading the code, not seen).
        if matches!(screen, Screen::Prompt { working: true, .. })
            && !matches!(self.screen, Screen::Prompt { working: true, .. })
        {
            self.status_at_work = self.host_status(cx);
        }
        // For a while after a long paste, Claude's footer says "paste again
        // to expand" in place of the mode and a plugin's note, which stay
        // what they were; so while it checks a pasted image's path.
        if let (
            Screen::Prompt {
                mode, plugin_note, ..
            },
            Screen::Prompt {
                mode: shown,
                plugin_note: shown_note,
                ..
            },
        ) = (&mut screen, &self.screen)
            && mode.is_none()
            && rows
                .iter()
                .any(|row| row.contains("paste again to expand") || row.contains(PASTING))
        {
            *mode = *shown;
            if !shown_note.is_empty() {
                *plugin_note = shown_note.clone();
            }
        }
        if screen == self.screen {
            self.settling = None;
            // Claude's list of sessions reads as the same screen as what
            // came before it, such as "Resume this session with" after a
            // stop elsewhere.
            let session_list = is_session_list(&rows);
            if session_list != self.session_list {
                self.session_list = session_list;
                cx.notify();
            }
            // Rows that fill in at the bottom show at once; rows that go
            // empty only with the next screen, as Claude clears rows for a
            // moment while it draws them again.
            self.set_clip(&screen, &rows, false, cx);
            // A stop right after a send can leave the screen as it was, with
            // the message Claude puts back where it showed while it went.
            if matches!(screen, Screen::Prompt { .. }) {
                self.take_claude_input(window, cx);
            }
            return;
        }
        // The footer's status changes as Claude works, and Claude's input row
        // is hidden as soon as it shows; only its going away needs to settle,
        // as Claude clears and draws again in steps.
        if matches!(screen, Screen::Prompt { .. }) {
            self.settling = None;
            self.apply_screen(screen, window, cx);
            return;
        }
        // What a command you sent from the box leads to, as the panel of
        // /help or the picker of /model, is the screen you wait for and
        // shows at once. While it settled, the box still hid its last rows,
        // with the hint, for 0.3 s, and then moved it up by as many
        // (`modelat.py slash` of 2026-11-18: the panel whole 640 ms after
        // Enter, 290 ms after it came).
        // So does Claude's list for going back, which two Escapes open:
        // the keys that pick in it come right after, and its last rows,
        // with the row the cursor starts on, were hidden for those 0.3 s.
        if screen == Screen::Question && (self.answers_command(cx) || shows_rewind(&rows)) {
            self.settling = None;
            self.apply_screen(screen, window, cx);
            return;
        }
        if self
            .settling
            .as_ref()
            .is_some_and(|(settling, _)| *settling == screen)
        {
            return;
        }
        let check = cx.spawn_in(window, async move |this, cx| {
            cx.background_executor().timer(SCREEN_SETTLE).await;
            this.update_in(cx, |this, window, cx| {
                let Some((screen, _)) = this.settling.take() else {
                    return;
                };
                let rows = screen_rows(this.context.terminal.read(cx));
                if this.read_tab_screen(&rows, cx) == screen {
                    this.apply_screen(screen, window, cx);
                } else {
                    this.screen_changed(window, cx);
                }
            })
            .ok();
        });
        self.settling = Some((screen, check));
    }

    fn apply_screen(&mut self, screen: Screen, window: &mut Window, cx: &mut Context<Self>) {
        let is_prompt = matches!(screen, Screen::Prompt { .. });
        if self.context.preview {
            // The preview's own input row has no footer Claude's has, so
            // Claude's input row means your first message started Claude.
            if !is_prompt {
                let rows = screen_rows(self.context.terminal.read(cx));
                self.set_clip(&screen, &rows, true, cx);
                return;
            }
            self.context.preview = false;
            // Claude started with the preview's message, which no longer
            // waits as the draft, unless it goes again below. When neither
            // the script's title for it nor the one for opening an old
            // background session was seen, as with Zed busy meanwhile, it
            // isn't known whether Claude has it: it comes back into the box.
            let unconfirmed = match self.preview_message.take() {
                Some(message) => {
                    self.save_draft_now(cx).detach_and_log_err(cx);
                    (!self.preview_read && self.resend_preview_message.is_none())
                        .then_some(message)
                }
                None => None,
            };
            if let Some(message) = unconfirmed {
                let empty = self.message_editor.read(cx).is_empty(cx);
                let editor = self.message_editor.read(cx).editor().clone();
                editor.update(cx, |editor, cx| {
                    if empty {
                        editor.set_text(message.as_str(), window, cx);
                        editor.select_all(&editor::actions::SelectAll, window, cx);
                    } else {
                        editor.move_to_beginning(&editor::actions::MoveToBeginning, window, cx);
                        editor.insert(&format!("{message}\n"), window, cx);
                    }
                });
                self.draft_changed.store(true, Ordering::Relaxed);
                self.show_toast(
                    "Claude started, but whether it got your message isn't known: it is back in the box."
                        .into(),
                    cx,
                );
            }
            self.load_commands(cx);
            let placeholder = placeholder_for((self.context.agent)(cx));
            self.message_editor.update(cx, |editor, cx| {
                editor.set_placeholder_text(&placeholder, window, cx)
            });
            if let Some(message) = self.resend_preview_message.take() {
                let editor = self.message_editor.read(cx).editor().clone();
                if self.sending.is_some() {
                    // A message you sent meanwhile goes first; this one waits
                    // in the box, after what you typed since.
                    let empty = self.message_editor.read(cx).is_empty(cx);
                    editor.update(cx, |editor, cx| {
                        if empty {
                            editor.set_text(message.as_str(), window, cx);
                        } else {
                            editor.move_to_end(&editor::actions::MoveToEnd, window, cx);
                            editor.insert(&format!("\n{message}"), window, cx);
                        }
                    });
                } else {
                    // What you typed meanwhile stays in the box, as the next
                    // message, with its images and files.
                    self.send_message(Some(QueuedMessage::text(message)), false, window, cx);
                }
            }
        }
        let was_prompt = matches!(self.screen, Screen::Prompt { .. });
        let was_question = self.screen == Screen::Question;
        // A question the tab reads with no input row of Claude's before it:
        // the tab watched the session until now, just attached to it, or
        // its `ssh` started again, and Claude asked meanwhile. It is as new
        // to you as one that takes the input row's place. Not before
        // Claude ran in the tab, where the question is the folder trust
        // check, whose default answer, "No, exit", ends Claude: it never
        // takes the keys by itself, as the keys you go on typing for the
        // new tab would answer it; an arrow or Enter in the empty box
        // hands them over (`hand_keys_to_question`). For a few hours on
        // 2026-11-21 it took them a second after the box was empty, and
        // the Enter of a second message typed ahead picked "No, exit":
        // Claude never started and the message was lost (the review of
        // that day). And once for each time Claude asks: a question the tab
        // read before, with no input row of Claude's since, came to you
        // then, and the tab reads it again after its `ssh` started again or
        // the session came back from another Mac. From 2026-11-19 until
        // this rule such a question took the keys again, about a second
        // after the Mac woke, out of a box you had gone back to with
        // Ctrl+G, where a digit typed next picked an answer.
        let question_first_read = screen == Screen::Question
            && !was_prompt
            && !was_question
            && self.prompt_seen
            && !self.question_came;
        // Used up by the first screen read after the claim, whatever lets
        // that screen take the keys: from 2026-11-19 a question read first
        // came before it in the condition below, the mark stayed, and the
        // next screen that wasn't Claude's input row, as the note of a tab
        // that watches, moved the keys of a box you had come back to.
        let focus_after_claim = std::mem::take(&mut self.focus_after_claim);
        let rows = screen_rows(self.context.terminal.read(cx));
        self.session_list = is_session_list(&rows);
        self.set_clip(&screen, &rows, true, cx);
        if let Screen::Prompt { mode, .. } = &screen
            && (mode.is_some() || !rows.iter().any(|row| Mode::cut_off_footer(row)))
        {
            self.last_mode = *mode;
        }
        if let Screen::Prompt { input, .. } = &screen
            && input != self.claude_input()
        {
            self.claude_input_changed_at = Some(cx.background_executor().now());
        }
        // The times in which Claude puts a message into its input row end
        // with the screen that shows it didn't, see `input_expected`.
        if let Screen::Prompt { working, input, .. } = &screen {
            let now = cx.background_executor().now();
            if self.interrupted_at.is_some()
                && self.stop_took_effect_at.is_none()
                && !*working
                && matches!(self.screen, Screen::Prompt { working: true, .. })
            {
                self.stop_took_effect_at = Some(now);
            }
            if self.rewind_gone_at.is_none()
                && self
                    .rewind_shown
                    .as_ref()
                    .is_some_and(|(_, before)| input == before)
                && !shows_rewind(&rows)
                && !shows_history_search(&rows)
            {
                self.rewind_gone_at = Some(now);
            }
        }
        self.screen = screen;
        // See `sent_turn_may_run`.
        if matches!(self.screen, Screen::Prompt { working: true, .. }) {
            self.worked_since_send = true;
        } else if is_prompt && self.worked_since_send && !self.working(cx) {
            self.sent_turn_over = true;
        }
        if self.screen != Screen::Other {
            self.unread_since = None;
        } else if self.unread_since.is_none() {
            self.unread_since = Some(cx.background_executor().now());
        }
        if !is_prompt {
            self.prompt_since = None;
        } else if self.prompt_since.is_none() {
            self.prompt_since = Some(cx.background_executor().now());
        }
        if is_prompt {
            // Claude's banner may come after its input row, as when a tab
            // attaches before it has its size.
            if self.picked_model.is_none() {
                self.read_banner_model(cx);
            }
            self.prompt_seen = true;
            if !self.prompt_shown {
                usage::event(
                    "input-row-shown",
                    serde_json::json!({
                        "session": (self.context.session_id)(cx),
                        "terminal": self.context.terminal.entity_id().as_u64(),
                        "after_ms": self.created_at.elapsed().as_millis() as u64,
                    }),
                );
            }
            self.prompt_shown = true;
            self.starting = false;
            self.take_claude_input(window, cx);
            self.note_text_in_claude_input(window, cx);
            if self.picking_model && !was_prompt {
                self.read_picked_model(cx);
            }
            // Also after Ctrl+G to answer a question, as the box says then.
            if self.moved_focus || was_question {
                self.moved_focus = false;
                let terminal_focused = self
                    .context
                    .terminal_view
                    .upgrade()
                    .is_some_and(|view| view.read(cx).terminal_is_focused(window));
                if terminal_focused {
                    self.keys_why = Some(("input-row-back", Instant::now()));
                    self.message_editor.focus_handle(cx).focus(window, cx);
                }
            }
        } else if (was_prompt || question_first_read || focus_after_claim)
            && !self.back_at_shell(&self.screen, cx)
        {
            self.left_prompt_at = Some(cx.background_executor().now());
            self.left_prompt_unseen = !(window.is_window_active() && self.has_the_keys(window, cx));
            self.turned_to_question = false;
            self.screen_left_prompt(window, cx);
        }
        if is_prompt {
            self.focus_after_claim = false;
            self.redrew_unreadable = false;
            self.question_came = false;
            self.keys_left_in_terminal = false;
            self.handed_at = None;
            self.turned_to_question = false;
        } else if self.screen == Screen::Question {
            self.question_came = true;
        }
        if self.back_at_shell(&self.screen, cx) {
            self.last_mode = None;
        }
        self.raise_terminal_rows(window, cx);
        cx.notify();
    }

    /// Claude shows something else than its input row: a question takes
    /// the keys, unless you write in the box. A background session can have
    /// the size of another terminal, larger than this one, whose screen
    /// this one can't read; the host tells, also while you write in the box,
    /// and the box gives the session its size then.
    fn screen_left_prompt(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Claude's list of sessions takes what you type as a new session's
        // task, as after the session ended there. A screen with nothing
        // on it has nothing to give the keys to: Claude clears the screen
        // for a moment between two of its views, as before its list of
        // sessions after /exit, and what comes next isn't known yet.
        let rows = screen_rows(self.context.terminal.read(cx));
        if is_session_list(&rows) || rows.iter().all(|row| row.trim().is_empty()) {
            return;
        }
        // Between a command that leaves for Claude's list of sessions and
        // the list, whatever shows is the list on its way, as its first
        // rows drawn before its input row over a slow connection.
        if self.command_entered_at.is_some() && leaves_for_session_list(&self.command_text) {
            return;
        }
        // A window in the back moves no keys and claims nothing, and asking
        // the host now would hold off the claim when it comes forward; it
        // looks again then.
        if !window.is_window_active() {
            return;
        }
        // The view a key of Claude's opened is the screen you wait for,
        // also with text in the box, and at once: Claude's transcript
        // (Ctrl+O) is no question, and waited below for the host to tell
        // the session's size, which it may be asked only every 5 s (first
        // end to end run of 2026-11-21).
        if self.shows_awaited_view(window, cx) {
            self.awaited_view = None;
            // Your key opened it: its keys are its own at once.
            self.turned_to_question = true;
            self.move_focus_to_terminal(window, cx);
            return;
        }
        let move_focus = self.may_move_focus(window, cx);
        let now = cx.background_executor().now();
        // A tab you switch to gets its size as it shows, and the box gets
        // the keys before Claude drew for it: the wait below counts from
        // now, or the host would tell the size before and the box would
        // claim the size the tab gives the session by itself (the rule of
        // 2026-10-18 in `claim_session_size`, which a question that takes
        // the keys on a switch to its tab came before, since 2026-11-18).
        self.note_terminal_size(now, cx);
        // While the terminal changes size, as when the box gives the session
        // this terminal's size or a tab is first drawn, Claude draws for the
        // new size and what shows meanwhile isn't a question yet: the box
        // looks again once that is over.
        let claim_wait = self.size_claimed_at.map_or(Duration::ZERO, |at| {
            (SIZE_CLAIM_HOLD + SIZE_CLAIM_DELAY).saturating_sub(now.saturating_duration_since(at))
        });
        let resize_wait = self.last_size.map_or(Duration::ZERO, |(_, at)| {
            SIZE_CLAIM_DELAY.saturating_sub(now.saturating_duration_since(at))
        });
        let wait = claim_wait.max(resize_wait).max(self.took_back_wait(now));
        if !wait.is_zero() {
            cx.spawn_in(window, async move |this, cx| {
                cx.background_executor().timer(wait).await;
                this.update_in(cx, |this, window, cx| {
                    if !matches!(this.screen, Screen::Prompt { .. })
                        && !this.back_at_shell(&this.screen, cx)
                    {
                        this.screen_left_prompt(window, cx);
                    }
                })
                .ok();
            })
            .detach();
            return;
        }
        if self.background_pid(cx).is_none() {
            if move_focus {
                self.move_focus_to_terminal(window, cx);
            }
            return;
        }
        // The host was asked a moment ago: a question that reads as one
        // takes the keys; another screen, maybe another terminal's, is
        // looked at again once the host may be asked.
        let asked_wait = gap_left(self.size_asked_at, now);
        if !asked_wait.is_zero() {
            // So does what a command you just sent from the box leads to,
            // whatever it reads as: /status of Claude Code 2.1.330 in a
            // tab of about 50 columns is taller than the screen, its hint
            // out of view, and read as something else it kept the keys in
            // the box, where the arrows don't reach it (2026-11-21).
            if self.screen == Screen::Question || self.answers_command(cx) {
                if move_focus {
                    self.move_focus_to_terminal(window, cx);
                }
            } else {
                cx.spawn_in(window, async move |this, cx| {
                    cx.background_executor().timer(asked_wait).await;
                    this.update_in(cx, |this, window, cx| {
                        if !matches!(this.screen, Screen::Prompt { .. })
                            && !this.back_at_shell(&this.screen, cx)
                        {
                            this.screen_left_prompt(window, cx);
                        }
                    })
                    .ok();
                })
                .detach();
            }
            return;
        }
        // A question on the screen of this size takes the keys, also when
        // the host is slow to tell.
        let this_size = self.terminal_size(cx);
        let session_size = self.session_size(cx);
        self.size_asked_at = Some(now);
        // Since Claude's input row went; you may have used this machine
        // while the screen settled or the terminal changed size.
        let changed_at = self.left_prompt_at.unwrap_or(now);
        cx.spawn_in(window, async move |this, cx| {
            let mut timeout = futures::FutureExt::fuse(
                cx.background_executor().timer(Duration::from_millis(1500)),
            );
            let session_size = futures::FutureExt::fuse(session_size);
            futures::pin_mut!(session_size);
            let session_size = futures::select_biased! {
                size = session_size => size,
                _ = timeout => None,
            };
            this.update_in(cx, |this, window, cx| {
                if session_size.is_some_and(|size| size != this_size)
                    && this.terminal_size(cx) == this_size
                {
                    if this.may_claim_size(window, cx)
                        && used_since(changed_at, cx.background_executor().now())
                    {
                        // The keys go to Claude's question once it draws it
                        // for this size.
                        this.focus_after_claim = move_focus;
                        this.give_session_this_size_soon(window, cx);
                    }
                } else if !matches!(this.screen, Screen::Prompt { .. })
                    && this.may_move_focus(window, cx)
                {
                    this.move_focus_to_terminal(window, cx);
                }
            })
            .ok();
        })
        .detach();
    }

    /// Claude asks and the keys are in the box: you hand them to the
    /// question with an arrow or Enter in the empty box, as with Ctrl+G or
    /// the Answer button. Up or Down goes on to the question, where it
    /// moves the cursor, which answers nothing; Enter doesn't, so the
    /// Enter that hands the keys over never confirms an answer, and the
    /// bottom row then says that you answer in the terminal. Letters and
    /// digits always go into the box. Not while a message of the box
    /// waits behind the question, nor at a screen the box can't read as
    /// a question.
    ///
    /// The keys stay in the box when Claude asks while it holds text, a
    /// message of it waits, or you typed in the last second
    /// (`may_move_focus`), and nothing moves them later but you. For a
    /// few hours on 2026-11-21 the question took them by itself a second
    /// after the box was empty: with the draft deleted and 1.4 s of
    /// thought, the "2" of "2 things to fix" picked "2. Yes, and always
    /// allow access to …" of a permission question, the command ran and
    /// the rule stayed; the "1" starting the message after one that
    /// waited behind a question picked "1. Yes"; and at the folder trust
    /// check the Enter of a second message typed ahead picked "No, exit"
    /// (the review of that day, Claude Code 2.1.330). Before that the
    /// keys stayed, the arrows did nothing and the Enter of the empty box
    /// went to Claude, which confirmed the answer under the cursor.
    fn hand_keys_to_question(
        &mut self,
        key: Option<&str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.asks_at_empty_box(cx) {
            return false;
        }
        // A message of the box waits behind the question: the keys stay
        // here, where the next message starts, and the bottom row tells
        // how to answer. Until 2026-11-21 an arrow or Enter did nothing
        // then, and at the folder trust check Down said "Claude doesn't
        // run in this tab yet" (the second review of that day).
        if self.sending.is_some() || !self.queued.is_empty() {
            self.hint(
                key.unwrap_or("enter"),
                "Your message goes after Claude's question: Ctrl+G to answer it",
                cx,
            );
            return true;
        }
        self.used("keys-to-question", Via::Key, cx);
        self.move_focus_to_terminal(window, cx);
        self.down_went = key == Some("down");
        if let Some(keystroke) = key.and_then(|key| gpui::Keystroke::parse(key).ok()) {
            // As the terminal sends the key in the mode Claude set.
            self.context
                .terminal
                .update(cx, |terminal, _| terminal.try_keystroke(&keystroke, false));
        }
        true
    }

    /// Claude asks, on a screen the box settled on, and the box is empty.
    fn asks_at_empty_box(&self, cx: &App) -> bool {
        self.screen == Screen::Question
            && self.screen_now(cx) == Screen::Question
            && (self.context.agent)(cx) == claude_sessions::Agent::Claude
            && !self.context.preview
            && !self.watches(cx)
            && self.message_editor.read(cx).is_empty(cx)
            && self.editing_queued.is_none()
    }

    /// And no message of the box waits: the keys can go to the question.
    fn question_may_get_keys(&self, cx: &App) -> bool {
        self.asks_at_empty_box(cx) && self.sending.is_none() && self.queued.is_empty()
    }

    /// The box got the keys from outside the tab, as on a click on the
    /// session's row or a switch to its tab, and they were at Claude's
    /// question when they left the tab: the question has them again. A
    /// click on the row of a session that asks is you turning to its
    /// question, and the arrows and Enter you press next answer it. One
    /// you left for the box yourself, with Ctrl+G, Back or a click into
    /// the box, keeps the keys there, as they left the tab from the box.
    ///
    /// Until 2026-11-21 the keys came back to the box, where the Enter of
    /// the empty box went to Claude and confirmed the question's first
    /// answer, while the arrows did nothing. Since that Enter only hands
    /// the keys over (`hand_keys_to_question`), the Enter after a click
    /// on the row answered nothing (twice in two runs of
    /// `nav_scenarios.py` that day, the scenario of a session that asks).
    fn give_keys_back_to_question(
        &mut self,
        by_row: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if std::mem::take(&mut self.keys_left_in_terminal)
            && window.is_window_active()
            && self
                .message_editor
                .focus_handle(cx)
                .contains_focused(window, cx)
            && self.question_may_get_keys(cx)
        {
            // Only a click on the session's row is you turning to the
            // question; a tab switched to is guarded (`handed_at`).
            self.turned_to_question = by_row;
            self.move_focus_to_terminal(window, cx);
        }
    }

    /// The sidebar brings this tab forward for a click on its session's
    /// row, or for Enter on that row: see `row_clicked_at`.
    pub(crate) fn note_row_click(&mut self, cx: &App) {
        self.row_clicked_at = Some(cx.background_executor().now());
    }

    /// How long ago the keys went to what Claude shows without an act of
    /// yours at it, while what you type is still taken as meant for the
    /// box, see `handed_at`.
    fn guarded_since(&self, cx: &App) -> Option<Duration> {
        let since = cx
            .background_executor()
            .now()
            .saturating_duration_since(self.handed_at?);
        (since < QUESTION_GUARD && !matches!(self.screen_now(cx), Screen::Prompt { .. }))
            .then_some(since)
    }

    /// A question that came while you weren't in this tab, its window in
    /// the back or the keys elsewhere in the window, as in a tab behind
    /// another, takes the keys once the tab has them in the window in
    /// front, as it would have when it came; one you left for the box
    /// keeps them there. Before 2026-11-18 only the window counted: in a
    /// tab you switched to, Up and Down went through the box's history and
    /// digits into the box until Ctrl+G (3 of 7 clicks on a row that asked
    /// were followed by an Enter in the empty box). Since 2026-11-19 a
    /// question counts as having come when the tab first reads it, also
    /// with no input row of Claude's before it (`question_first_read` in
    /// `apply_screen`): one Claude asked while the tab watched the session
    /// shown on another Mac, before the tab attached, or while its `ssh`
    /// was away kept the keys in the box the same way.
    fn give_keys_to_unseen_question(
        &mut self,
        turned_to_it: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.screen == Screen::Question
            && self.left_prompt_unseen
            && window.is_window_active()
            && self.has_the_keys(window, cx)
        {
            self.left_prompt_unseen = false;
            // A click on its session's row: you turned to the question.
            // A tab or window that came to the front another way may have
            // you typing on.
            self.turned_to_question = turned_to_it;
            self.screen_left_prompt(window, cx);
        }
    }

    /// The sidebar covers a preview's tab while its shell shows the typed
    /// command (`TerminalView::cover_content`); it shows once the script
    /// drew the conversation and its input row for the size the tab has
    /// with this box, a moment after the screen last changed.
    fn uncover_once_drawn(&mut self, rows: &[String], cx: &mut Context<Self>) {
        let Some(view) = self.context.terminal_view.upgrade() else {
            return;
        };
        let drawn = preview_input_rows(rows).is_some() && {
            let view = view.read(cx);
            view.content_covered()
                && view.sized_with_input()
                && view.sized_with_extra_rows() == view.bottom_clip().extra_rows
        };
        if !drawn {
            return;
        }
        let view = view.downgrade();
        self.uncover = cx.spawn(async move |_, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(50))
                .await;
            view.update(cx, |view, cx| view.uncover_content(cx)).ok();
        });
    }

    fn move_focus_to_terminal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // What you type into Claude's list of sessions starts a new session,
        // also when the list came while the box waited for the host.
        if is_session_list(&screen_rows(self.context.terminal.read(cx))) {
            return;
        }
        log::debug!(
            "claude tab {:?} box gives the keys to the terminal",
            self.context.terminal.entity_id()
        );
        if let Some(view) = self.context.terminal_view.upgrade() {
            let why = if self.screen == Screen::Question { "question" } else { "screen" };
            self.keys_why = Some((why, Instant::now()));
            view.read(cx).terminal_focus_handle().focus(window, cx);
            self.moved_focus = true;
            // What a command or key of yours opened, Claude's list for
            // going back, and a question you turned to are yours at once.
            let yours = self.turned_to_question
                || self.answers_command(cx)
                || shows_rewind(&screen_rows(self.context.terminal.read(cx)));
            self.handed_at = (!yours).then(|| cx.background_executor().now());
            self.down_went = false;
        }
    }

    fn set_clip(&self, screen: &Screen, rows: &[String], may_hide_more: bool, cx: &mut App) {
        let Some(view) = self.context.terminal_view.upgrade() else {
            return;
        };
        let empty_below = rows
            .iter()
            .rev()
            .take_while(|row| row.trim().is_empty())
            .count();
        // A local tab back at its shell, as after /exit, shows all its rows.
        // Before its script ran the shell is in front too, and the tab
        // keeps the rows it got for its box (`preset_box_rows`): without
        // them its session started with 6 rows fewer and drew again once
        // Claude's input row showed, which stood above the box until then
        // (42 and then 48 rows, 0.2 s apart, at every click on a session of
        // this machine on a test instance, 2026-11-19).
        let back_at_shell = self.back_at_shell(screen, cx);
        if back_at_shell && self.preview_script_seen.get() {
            view.update(cx, |view, cx| {
                view.set_bottom_clip(BottomClip::default(), cx);
                view.set_rows_above_input(Vec::new(), cx);
            });
            return;
        }
        // Claude's list of background tasks hides with its input row, and
        // shows again right above the box.
        let list = match screen {
            Screen::Prompt {
                rows: input_rows,
                list_rows,
                ..
            } if input_rows - list_rows <= MAX_HIDDEN_ROWS && *list_rows <= MAX_HIDDEN_ROWS => {
                let end = rows.len() - empty_below;
                rows[end.saturating_sub(*list_rows)..end]
                    .iter()
                    .filter(|row| !row.trim().is_empty())
                    .map(|row| SharedString::from(row.trim_end().to_string()))
                    .collect()
            }
            _ => Vec::new(),
        };
        let short_conversation = is_short_conversation(rows);
        let row_less = self.row_less.get();
        // While the terminal has the row less, the screen is the one Claude
        // drew for another terminal until it draws again; showing its bottom
        // rows would move the conversation.
        if row_less && !matches!(screen, Screen::Prompt { .. }) {
            return;
        }
        view.update(cx, |view, cx| {
            view.set_rows_above_input(list, cx);
            let empty_below = if may_hide_more {
                empty_below
            } else {
                empty_below.min(view.bottom_clip().hidden_rows)
            };
            let preview_rows = (self.context.preview && !matches!(screen, Screen::Prompt { .. }))
                .then(|| preview_input_rows(rows))
                .flatten();
            let clip = match screen {
                // The preview's own input row and hint, below the box's.
                _ if let Some(input_rows) = preview_rows => BottomClip {
                    extra_rows: (input_rows - empty_below.min(input_rows))
                        .max(view.bottom_clip().extra_rows),
                    hidden_rows: input_rows,
                },
                // The terminal keeps the most rows it got: a footer row that
                // comes and goes, such as a plugin's note, would otherwise
                // resize it each time, and Claude draws its whole screen
                // again after a resize. Empty rows under the footer, as right
                // after a resize until Claude draws again, don't count.
                // When the input row first shows, `SPARE_ROWS` more than it
                // takes; after that it grows only when the input row takes
                // more rows than it has.
                Screen::Prompt {
                    rows,
                    list_rows,
                    blank_above,
                    input,
                    ..
                } if rows - list_rows <= MAX_HIDDEN_ROWS && *list_rows <= MAX_HIDDEN_ROWS => {
                    let needed = rows - empty_below.min(*rows);
                    // The most rows an empty input row with its footer took
                    // since the tab got its width, and the row of notes
                    // above it, are what is hidden. Claude's own rows stay
                    // in place: its fullscreen renderer keeps a row for its
                    // spinner and one for notes above the input row, and
                    // draws a short conversation at the top, so hiding the
                    // empty rows above as well moved such a conversation by
                    // rows each time the spinner came or went, as a plugin's
                    // footer note moved a long one when it didn't fit.
                    let columns = self.context.terminal.read(cx).last_content().terminal_bounds.num_columns();
                    if self.most_rows.get().1 != columns {
                        self.most_rows.set((0, columns));
                    }
                    if input.is_empty() {
                        self.most_rows.set((self.most_rows.get().0.max(needed), columns));
                    }
                    let most = self.most_rows.get().0.max(needed);
                    // The message the box just pasted shows in Claude's input
                    // row for a moment; growing for it would resize the
                    // terminal once more for nothing.
                    let own_paste = self
                        .submitted_at
                        .is_some_and(|at| at.elapsed() < Duration::from_secs(1));
                    let extra_rows = match view.bottom_clip().extra_rows {
                        0 => needed + SPARE_ROWS,
                        // A tab that was a preview, or that took the size of
                        // the tab in front, has rows hidden already.
                        extra_rows if !self.prompt_seen => (needed + SPARE_ROWS).max(extra_rows),
                        extra_rows if own_paste => extra_rows,
                        // The list of background tasks grows a row at a time.
                        extra_rows if needed > extra_rows && *list_rows > 0 => needed + SPARE_ROWS,
                        extra_rows => extra_rows.max(needed),
                    };
                    // Rows the terminal gets now come empty under Claude's
                    // screen in the alternate screen until Claude draws for
                    // the new size, and would push its input row and notes
                    // into view for a frame, as when a preview becomes a
                    // Claude tab.
                    let grown = extra_rows.saturating_sub(view.bottom_clip().extra_rows);
                    let alternate_screen = self
                        .context
                        .terminal
                        .read(cx)
                        .last_content()
                        .mode
                        .contains(Modes::ALT_SCREEN);
                    let grown = if alternate_screen { grown } else { 0 };
                    // With a footer row less than the most, Claude's spinner
                    // and notes rows come a row lower, and hiding only the
                    // empty rows above the input row keeps the spinner
                    // right above the box. A short conversation, which
                    // Claude draws at the top under its banner, would move
                    // up a row each time instead, so there the rows hidden
                    // stay the same and the spinner's lowest row goes under
                    // the box.
                    let hidden_rows = if short_conversation {
                        // A row less hidden keeps the conversation in place
                        // while the terminal has a row less.
                        (rows - needed + most + 1).saturating_sub(usize::from(row_less))
                    } else {
                        (rows + blank_above).min(rows - needed + most + 1)
                    };
                    BottomClip {
                        extra_rows,
                        hidden_rows: (hidden_rows + grown).min(extra_rows),
                    }
                }
                // While Claude shows something else, the terminal keeps its
                // size and shows its bottom rows, or its top rows when the
                // bottom ones are empty, as under a list the fullscreen
                // renderer draws at the top or a short conversation. A
                // preview that sent your message keeps its input row hidden
                // until Claude draws, as the script took the hint under it
                // away.
                _ if self.context.preview && self.preview_sent => BottomClip {
                    hidden_rows: empty_below.max(view.bottom_clip().hidden_rows),
                    ..view.bottom_clip()
                },
                _ => BottomClip {
                    hidden_rows: empty_below,
                    ..view.bottom_clip()
                },
            };
            view.set_bottom_clip(clip, cx)
        });
    }

    /// Claude's screen takes fewer rows than the terminal: rows empty under
    /// its footer. (A narrower one shows when the host is asked, see
    /// `session_size`.)
    fn shows_smaller_screen(&self, rows: &[String]) -> bool {
        matches!(read_screen(rows), Screen::Prompt { .. })
            && rows.last().is_some_and(|row| row.trim().is_empty())
    }

    /// Claude Code draws a background session at the size of the terminal
    /// that attached to it or changed its size last. With the session open
    /// in another window or on another Mac too, this terminal shows a screen
    /// of the other one's size, smaller or larger, whose input row the box
    /// can't hide, until this terminal changes size. While you use this tab
    /// and the session has another size, the terminal gets a row less for a
    /// moment, so that `claude attach` here gives the session this
    /// terminal's size again; the other terminal does the same once you use
    /// it. The size of the session comes from its own terminal on the host,
    /// or from a screen that is smaller than this terminal.
    fn claim_session_size(&mut self, window: &Window, cx: &mut Context<Self>) {
        if !self.may_claim_size(window, cx) {
            if self.size_recheck {
                self.recheck_size_later(window, cx);
            }
            return;
        }
        let now = cx.background_executor().now();
        // A tab you switch to gets its size as it shows, before its screen
        // changed: that size reaches the session by itself.
        self.note_terminal_size(now, cx);
        // A claim that comes too soon after the last one still happens,
        // when the gap ends: an idle Claude draws nothing more that would
        // ask again.
        let claimed_wait = gap_left(self.size_claimed_at, now);
        if !claimed_wait.is_zero() {
            // Also past the gap for asking the host, which would make the
            // check wait a second time.
            let asked_wait = gap_left(self.size_asked_at, now);
            self.check_size_after(claimed_wait.max(asked_wait), window, cx);
            return;
        }
        // A terminal that just changed size, as a tab drawn for the first
        // time, gives the session that size itself, and shows a screen of
        // the size before until Claude draws again; the host may not tell
        // yet.
        let resized_wait = self.last_size.map_or(Duration::ZERO, |(_, at)| {
            SIZE_CLAIM_DELAY.saturating_sub(now.saturating_duration_since(at))
        });
        let resized_wait = resized_wait.max(self.took_back_wait(now));
        if !resized_wait.is_zero() {
            self.check_size_after(resized_wait, window, cx);
            return;
        }
        let rows = screen_rows(self.context.terminal.read(cx));
        if self.shows_smaller_screen(&rows) {
            // Another Mac's size since you last used this one: you went
            // there, and it keeps its size.
            if self
                .smaller_since
                .is_some_and(|since| !used_since(since, now))
            {
                self.recheck_size_later(window, cx);
                return;
            }
            self.give_session_this_size(cx);
            return;
        }
        // Looking again for a session known to have another size needs no
        // answer from the host until you use this machine.
        let by_you = self.user_claim_at.is_some_and(|at| {
            now.saturating_duration_since(at) < SIZE_CLAIM_GAP + SIZE_CLAIM_DELAY
        });
        let changed_at = self.smaller_since.or(self.left_prompt_at).unwrap_or(now);
        if self.size_recheck && !by_you && !used_since(changed_at, now) {
            self.recheck_size_later(window, cx);
            return;
        }
        let asked_wait = gap_left(self.size_asked_at, now);
        if !asked_wait.is_zero() {
            self.check_size_after(asked_wait, window, cx);
            return;
        }
        self.size_asked_at = Some(now);
        let this_size = self.terminal_size(cx);
        let session_size = self.session_size(cx);
        cx.spawn_in(window, async move |this, cx| {
            let Some(session_size) = session_size.await else {
                return;
            };
            this.update_in(cx, |this, window, cx| {
                // A terminal that changed size to the session's own while
                // in the back shows the screen before laid out again, which
                // Claude draws again only after a size change.
                // Once until Claude's input row shows again: a panel such as
                // /help reads the same.
                let unreadable =
                    this.prompt_shown && this.screen == Screen::Other && !this.redrew_unreadable;
                // A check that comes by itself, after the screen changed,
                // claims only when you used this machine since: you may have
                // gone to another Mac meanwhile.
                let now = cx.background_executor().now();
                let by_you = this.user_claim_at.is_some_and(|at| {
                    now.saturating_duration_since(at) < SIZE_CLAIM_GAP + SIZE_CLAIM_DELAY
                });
                let changed_at = this.smaller_since.or(this.left_prompt_at).unwrap_or(now);
                // You may have left the tab while the host answered.
                if (session_size != this_size || unreadable)
                    && this.terminal_size(cx) == this_size
                    && this.may_claim_size(window, cx)
                {
                    if by_you || used_since(changed_at, now) {
                        this.redrew_unreadable |= session_size == this_size;
                        this.give_session_this_size_soon(window, cx);
                    } else {
                        this.recheck_size_later(window, cx);
                    }
                }
            })
            .ok();
        })
        .detach();
    }

    /// Notes the terminal's size, and the time when it is another one than
    /// the last the box saw: the terminal gives the session that size by
    /// itself, and the host tells it a moment later.
    fn note_terminal_size(&mut self, now: Instant, cx: &App) {
        let size = self.terminal_size(cx);
        if self.last_size.is_none_or(|(last, _)| last != size) {
            self.last_size = Some((size, now));
        }
    }

    /// A claim you made by using the tab: coming back to it, a click or a
    /// key. Unlike one that comes by itself, it needs no use of this machine
    /// since the screen changed.
    fn claim_size_for_you(&mut self, window: &Window, cx: &mut Context<Self>) {
        self.user_claim_at = Some(cx.background_executor().now());
        self.claim_session_size(window, cx);
    }

    /// How long the box still waits, as after the terminal changed size,
    /// since the tab took its session back from another tab: `zed-term`
    /// gives the session this tab's size as it does, and for a moment the
    /// host still tells the other tab's size and the screen is the one drawn
    /// for it. A claim then gave the session a row less and back, so Claude
    /// drew it two more times (2026-11-15).
    fn took_back_wait(&self, now: Instant) -> Duration {
        self.stopped_watching_at.map_or(Duration::ZERO, |at| {
            SIZE_CLAIM_DELAY.saturating_sub(now.saturating_duration_since(at))
        })
    }

    /// You use this tab: its window is the active one, the focus is in the
    /// tab, and someone uses this machine. A Mac whose Zed shows the session
    /// in its active window while you work on another Mac doesn't take the
    /// size back.
    fn may_claim_size(&self, window: &Window, cx: &App) -> bool {
        // Zed brings each window forward as it quits.
        !workspace::is_quitting()
            && !self.watches(cx)
            && window.is_window_active()
            && (self.has_the_keys(window, cx) || self.shows_in_window(window, cx))
            && recent_projects::disconnected_overlay::user_is_present()
    }

    /// The tab is in view in this window, also with the keys elsewhere, as
    /// in the editor: in front of its pane, in the terminal panel that is
    /// open, of the project the window shows.
    fn shows_in_window(&self, window: &Window, cx: &App) -> bool {
        let (Some(view), Some(workspace)) = (
            self.context.terminal_view.upgrade(),
            self.context.workspace.upgrade(),
        ) else {
            return false;
        };
        let project_shown = window
            .root::<workspace::MultiWorkspace>()
            .flatten()
            .is_some_and(|multi_workspace| multi_workspace.read(cx).workspace() == &workspace);
        if !project_shown {
            return false;
        }
        let workspace = workspace.read(cx);
        let in_front = |pane: &Entity<workspace::Pane>| {
            pane.read(cx)
                .active_item()
                .is_some_and(|item| item.item_id() == view.entity_id())
        };
        let in_open_panel = workspace
            .panel::<terminal_view::terminal_panel::TerminalPanel>(cx)
            .is_some_and(|panel| {
                let dock = workspace.dock_at_position(panel.read(cx).position(window, cx));
                dock.read(cx)
                    .visible_panel()
                    .is_some_and(|visible| visible.panel_id() == panel.entity_id())
                    && panel.read(cx).panes().into_iter().any(|pane| in_front(&pane))
            });
        in_open_panel || workspace.panes().iter().any(in_front)
    }

    fn has_the_keys(&self, window: &Window, cx: &App) -> bool {
        self.message_editor
            .focus_handle(cx)
            .contains_focused(window, cx)
            || self
                .context
                .terminal_view
                .upgrade()
                .is_some_and(|view| view.read(cx).terminal_is_focused(window))
    }

    /// The session has another size, and nobody used this machine since
    /// the screen changed: the tab looks again soon whether you do, while it
    /// has the keys or is in view in the window in front, so that using this
    /// Mac again claims without a click. Only the idle time is read then.
    fn recheck_size_later(&mut self, window: &Window, cx: &mut Context<Self>) {
        self.size_recheck = window.is_window_active()
            && (self.has_the_keys(window, cx) || self.shows_in_window(window, cx));
        if self.size_recheck {
            self.check_size_after(SIZE_RECHECK, window, cx);
        }
    }

    /// Gives the session this terminal's size now, or once the last time is
    /// long enough ago.
    fn give_session_this_size_soon(&mut self, window: &Window, cx: &mut Context<Self>) {
        let wait = gap_left(self.size_claimed_at, cx.background_executor().now());
        if wait.is_zero() {
            self.give_session_this_size(cx);
        } else {
            self.check_size_after(wait, window, cx);
        }
    }

    fn check_size_after(&mut self, delay: Duration, window: &Window, cx: &mut Context<Self>) {
        // A check due sooner stays; one due later gives way.
        let due = cx.background_executor().now() + delay;
        if self.size_check.as_ref().is_some_and(|(at, _)| *at <= due) {
            return;
        }
        let task = cx.spawn_in(window, async move |this, cx| {
            cx.background_executor().timer(delay).await;
            this.update_in(cx, |this, window, cx| {
                this.size_check = None;
                this.claim_session_size(window, cx);
            })
            .ok();
        });
        self.size_check = Some((due, task));
    }

    /// What `read_screen` makes of Claude's screen now, with the rows,
    /// the terminal's size and the version of Claude Code, written so that
    /// the rows go into a test as they are.
    fn screen_report(&self, cx: &App) -> String {
        let rows = screen_rows(self.context.terminal.read(cx));
        let (lines, columns) = self.terminal_size(cx);
        let hidden = self
            .context
            .terminal_view
            .upgrade()
            .map_or(0, |view| view.read(cx).bottom_clip().hidden_rows);
        let version = (self.context.session_id)(cx)
            .and_then(|id| self.context.store.read(cx).live(&id)?.version.clone())
            .unwrap_or_else(|| "unknown".into());
        format!(
            "// Claude Code {version}, {columns} columns, {lines} rows, {hidden} hidden by the box.\n\
             // read_screen: {:?}\n\
             let screen = rows({:?});\n",
            read_screen(&rows),
            rows.join("\n"),
        )
    }

    /// A message comes back as the box can't read Claude's screen, which a
    /// new version of Claude Code can change.
    fn log_unread_screen(&self, cx: &App) {
        log::warn!(
            "claude tab {:?} box can't read Claude's input row:\n{}",
            self.context.terminal.entity_id(),
            self.screen_report(cx)
        );
    }

    /// Copy in the box with nothing selected there copies what is selected
    /// in the terminal: a click or a drag there leaves the keys in the box
    /// (`InputArea::on_click`), so the box's Copy is the one you press
    /// after selecting text of the conversation. With a selection in the
    /// box the editor copies it. With none in either, nothing is copied,
    /// as in Claude's own input row: the editor would copy the box's line,
    /// and a Claude Code that takes the mouse selects in its own view and
    /// copies when the drag ends, so the Copy you press after such a drag
    /// replaced what Claude had copied with your draft, or with nothing
    /// (the owner, on the first evening of the keys staying in the box,
    /// 2026-11-26; before that day the keys were in the terminal after the
    /// drag, where Copy with nothing selected does nothing).
    fn copy_terminal_selection(
        &mut self,
        _: &editor::actions::Copy,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let editor = self.message_editor.read(cx).editor().read(cx);
        let snapshot = editor.buffer().read(cx).snapshot(cx);
        let selection = editor.selections.newest_anchor();
        let box_selects =
            selection.start.to_offset(&snapshot) != selection.end.to_offset(&snapshot);
        let terminal_selects = self
            .context
            .terminal
            .read(cx)
            .last_content()
            .selection_text
            .as_ref()
            .is_some_and(|text| !text.is_empty());
        if box_selects {
            return;
        }
        if terminal_selects {
            self.context.terminal.update(cx, |terminal, _| terminal.copy(None));
            self.used("copy-terminal-selection", Via::Key, cx);
        } else {
            self.used("copy-nothing-selected", Via::Key, cx);
        }
        cx.stop_propagation();
    }

    fn copy_claude_screen(&mut self, _: &CopyClaudeScreen, _: &mut Window, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(self.screen_report(cx)));
    }

    fn terminal_size(&self, cx: &App) -> (usize, usize) {
        let bounds = self
            .context
            .terminal
            .read(cx)
            .last_content()
            .terminal_bounds;
        (bounds.num_lines(), bounds.num_columns())
    }

    /// The process of the background session this tab shows, which has a
    /// terminal of its own that every `claude attach` draws from. Not a
    /// plain Claude `zed-term` keeps: its terminal has the size of the tab
    /// that shows it.
    fn background_pid(&self, cx: &App) -> Option<u32> {
        (self.context.session_id)(cx).and_then(|id| {
            self.context
                .store
                .read(cx)
                .live(&id)
                .filter(|live| {
                    live.background && !live.plain && live.agent.shares_session_terminal()
                })
                .map(|live| live.pid)
        })
    }

    /// The rows and columns of the session's own terminal, where Claude
    /// runs, on this machine or the SSH host; none on Windows.
    fn session_size(&self, cx: &mut Context<Self>) -> Task<Option<(usize, usize)>> {
        let Some(pid) = self.background_pid(cx) else {
            return Task::ready(None);
        };
        // `stty -F` on Linux, `stty -f` on macOS.
        let script = format!(
            "tty=$(ps -o tty= -p {pid} | tr -d ' '); \
             stty -F /dev/$tty size 2>/dev/null || stty -f /dev/$tty size"
        );
        let workspace = self.context.workspace.clone();
        let remote = self.context.host.is_some();
        // While Zed connects to the host again it can't be asked, which is
        // no error: each key typed in the box then left "no remote
        // connection" in Zed's log (four on 2026-11-18).
        if remote
            && !self
                .context
                .project
                .read(cx)
                .remote_connection_state(cx)
                .is_some_and(crate::remote::is_up)
        {
            return Task::ready(None);
        }
        cx.spawn(async move |_, cx| {
            let output = if remote {
                if crate::remote::host_is_windows(&workspace, cx).unwrap_or(true) {
                    return None;
                }
                crate::remote::run(&workspace, "sh", &["-c", &script], None, cx)
                    .await
                    .log_err()?
            } else if cfg!(windows) {
                return None;
            } else {
                util::command::new_command("sh")
                    .arg("-c")
                    .arg(&script)
                    .output()
                    .await
                    .log_err()?
                    .stdout
            };
            let text = String::from_utf8(output).ok()?;
            let mut numbers = text.split_whitespace().map(|number| number.parse().ok());
            Some((numbers.next()??, numbers.next()??))
        })
    }

    /// A row less for a moment, which `claude attach` in this terminal
    /// passes on to the session, and then the rows it had.
    fn give_session_this_size(&mut self, cx: &mut Context<Self>) {
        let Some(view) = self.context.terminal_view.upgrade() else {
            return;
        };
        let clip = view.read(cx).bottom_clip();
        if clip.extra_rows == 0 {
            return;
        }
        self.size_claimed_at = Some(cx.background_executor().now());
        self.size_recheck = false;
        // The row goes at the bottom, and the terminal's rows keep to its
        // bottom edge; a short conversation, which Claude draws at the top,
        // stays in place with a row less hidden instead.
        let short_conversation =
            is_short_conversation(&screen_rows(self.context.terminal.read(cx)));
        let shorter = BottomClip {
            extra_rows: clip.extra_rows - 1,
            hidden_rows: clip
                .hidden_rows
                .saturating_sub(usize::from(short_conversation))
                .min(clip.extra_rows - 1),
        };
        view.update(cx, |view, cx| view.set_bottom_clip(shorter, cx));
        self.row_less.set(true);
        let row_less = self.row_less.clone();
        // `claude attach` reports a size only when it changed, so the row
        // less has to last until it saw it.
        cx.spawn(async move |_, cx| {
            cx.background_executor().timer(SIZE_CLAIM_HOLD).await;
            row_less.set(false);
            view.update(cx, |view, cx| {
                // The rows hidden now are those of Claude's screen at the
                // shorter size, which the box read meanwhile, and the row
                // the terminal gets back comes empty under it in the
                // alternate screen, until Claude draws again.
                let now = view.bottom_clip();
                if now.extra_rows == shorter.extra_rows {
                    let alternate_screen = view
                        .terminal()
                        .read(cx)
                        .last_content()
                        .mode
                        .contains(Modes::ALT_SCREEN);
                    let hidden_rows = now.hidden_rows + usize::from(alternate_screen);
                    view.set_bottom_clip(
                        BottomClip {
                            extra_rows: clip.extra_rows,
                            hidden_rows: hidden_rows.min(clip.extra_rows),
                        },
                        cx,
                    );
                }
            });
        })
        .detach();
    }

    /// A local tab whose Claude ended, as after /exit or `claude stop`, shows
    /// its shell again.
    fn back_at_shell(&self, screen: &Screen, cx: &App) -> bool {
        // Asked first, as it notes the program in front.
        self.shell_in_front(cx) && !matches!(screen, Screen::Prompt { .. })
    }

    /// The local tab's shell has the terminal again, whatever its screen
    /// still shows, as Claude's last screen after it was killed.
    fn shell_in_front(&self, cx: &App) -> bool {
        let terminal = self.context.terminal.read(cx);
        // A tab whose program is the attach script has no shell to go back
        // to: one on an SSH host, and since 2026-11-19 the tab of a Claude
        // session of this machine, whose own process is the script.
        if self.context.host.is_some() || terminal.task().is_some() {
            return false;
        }
        let in_front = terminal
            .shell_pid()
            .is_some_and(|shell| terminal.pid() == Some(shell));
        // Asked of the terminal, which knows when it can't tell yet: on
        // macOS the tab's own process is `login`, and the shell it starts
        // is known only after the shell's first output. Until 2026-11-19
        // any process in front other than `shell_pid` counted, which until
        // then is `login`: a box attached in that moment took the shell
        // for the script, and gave back the tab's rows once the shell
        // showed the typed command, before the script ran.
        if terminal.shell_runs_program() {
            self.preview_script_seen.set(true);
        }
        // A preview's script runs as a program of its own, and the shell is
        // in front before the script starts too: only once the script ran,
        // as when the Claude it started ended before its input row showed.
        if self.context.preview {
            return in_front && self.preview_script_seen.get();
        }
        in_front
    }

    /// The box has the focus and nothing in it that the next keys would
    /// belong to.
    /// The rows the box's text takes, as many as it shows at most.
    fn box_lines(&self, cx: &mut App) -> u32 {
        let editor = self.message_editor.read(cx).editor().clone();
        editor
            .update(cx, |editor, cx| {
                // Copilot's suggestion shows as text after the cursor; only
                // what you wrote sets the height, so it doesn't jump.
                let snapshot = editor.display_snapshot(cx);
                let end = snapshot.buffer_snapshot().max_point();
                snapshot
                    .point_to_display_point(end, editor::Bias::Left)
                    .row()
                    .0
                    + 1
            })
            .clamp(1, MAX_LINES)
    }

    /// While the terminal's bottom rows must show, as Claude's question and
    /// its answers, or Claude's own input row after Ctrl+G, the box still
    /// grows over the terminal with its lines, its images and the messages
    /// that wait, and what the
    /// terminal shows moves up by as many rows, its top ones going out of
    /// view (`TerminalView::set_raised_rows`); empty rows at its bottom can
    /// go under the box. The terminal keeps its size, as a smaller one makes
    /// Claude draw everything again. Before 2026-11-14 the box kept the
    /// height of one line then, and showed only the last line you wrote.
    fn rows_to_raise(&self, lines: u32, window: &Window, cx: &App) -> usize {
        let Some(view) = self.context.terminal_view.upgrade() else {
            return 0;
        };
        let view = view.read(cx);
        let bottom_rows_show = view.shows_hidden_rows(window, cx)
            || !(matches!(self.screen, Screen::Prompt { .. }) || self.context.preview);
        if !bottom_rows_show || self.rest_height.is_none() {
            return 0;
        }
        // The waiting messages and the thumbnails, as last drawn.
        let above_text = self
            .measured_height
            .get()
            .map_or(px(0.), |(_, _, above_text)| above_text);
        let growth = box_line_height(cx) * lines.saturating_sub(1) as f32 + above_text;
        let terminal = self.context.terminal.read(cx);
        let row = terminal.last_content().terminal_bounds.line_height;
        if growth <= px(0.) || row <= px(0.) {
            return 0;
        }
        let covered = (growth / row).ceil() as usize;
        let empty_below = screen_rows(terminal)
            .iter()
            .rev()
            .take_while(|row| row.trim().is_empty())
            .count();
        covered.saturating_sub(empty_below.saturating_sub(view.hidden_rows_now(window, cx)))
    }

    /// Moves the terminal's rows up for the box now, as the text or the
    /// screen changed, rather than a frame later from `render`.
    fn raise_terminal_rows(&self, window: &Window, cx: &mut Context<Self>) {
        let lines = self.box_lines(cx);
        let rows = self.rows_to_raise(lines, window, cx);
        if let Some(view) = self.context.terminal_view.upgrade() {
            view.update(cx, |view, cx| view.set_raised_rows(rows, cx));
        }
    }

    /// Claude took a command sent from the box a moment ago: what shows
    /// now is what the command leads to. So is what shows within 3 s of a
    /// command Claude isn't known to have taken: a panel the box can't
    /// read never counts as taken (`shows_command_taken`), as /status of
    /// Claude Code 2.1.330 in a tab of about 50 columns, taller than the
    /// screen, its hint out of view. Until 2026-11-21 that panel came
    /// within the second after your Enter and the keys stayed in the box
    /// ("Claude shows something above"), where the arrows don't reach it
    /// (the sweep of that day, and again in the review's probe of the
    /// first fix, which only looked at commands known as taken).
    ///
    /// Only for a command that went at your Enter (`command_at_enter`).
    /// One that waited in the box until Claude was done goes seconds
    /// later, with you elsewhere: what it leads to comes by itself, takes
    /// the keys by the rules of a question that comes, and is guarded.
    /// Until 2026-11-21 it counted as opened by you, from when Claude
    /// took the command: /memory sent while Claude worked opened its
    /// panel 6 s later, and a sentence begun 0.4 s after the panel showed
    /// vanished into it (the third review of that day, Claude Code
    /// 2.1.330).
    ///
    /// Never for a command that leaves for Claude's list of sessions
    /// (`leaves_for_session_list`): what follows it is the list, also in
    /// the frames before the box knows it. After /exit in a tab of 30
    /// columns the screen is empty for a moment (0.16 s on a test
    /// instance) and then shows the list; when the empty screen stayed
    /// for the 0.3 s a screen needs to count, it was "what the command
    /// leads to" and got the keys, until the list was known and the box
    /// took them back (`narrow_exit_then_message` failed so in the full
    /// run of 2026-11-21, once in many runs).
    fn answers_command(&self, cx: &App) -> bool {
        self.command_at_enter
            && !leaves_for_session_list(&self.command_text)
            && (self.command_taken_at.is_some_and(|taken| {
                cx.background_executor().now().saturating_duration_since(taken) < COMMAND_ANSWER
            }) || (self.command_entered_at.is_some()
                && self
                    .submitted_at
                    .is_some_and(|submitted| submitted.elapsed() < COMMAND_ANSWER)))
    }

    fn may_move_focus(&self, window: &Window, cx: &App) -> bool {
        let answers_command = self.answers_command(cx);
        // A window in the back can show the screen of another window's size,
        // which looks like something else than Claude's input row.
        window.is_window_active()
            && self
                .message_editor
                .focus_handle(cx)
                .contains_focused(window, cx)
            && self.message_editor.read(cx).is_empty(cx)
            // A message of the box that waits or is on its way: what you
            // type next is the one after it.
            && self.sending.is_none()
            && self.queued.is_empty()
            && (answers_command
                || self.last_edit.is_none_or(|edited| {
                    cx.background_executor().now().saturating_duration_since(edited)
                        >= TYPING_PAUSE
                }))
    }

    /// Claude shows, this moment, the view that a key of its own opens,
    /// which the box sent in the last 3 s with nothing typed into the box
    /// since, and the box has the keys: that view takes them, also with a
    /// message half written in the box, which stays. Only that view: a
    /// question or anything else that comes in those 3 s follows its own
    /// rule.
    ///
    /// On 2026-11-21, for some hours, every key the box sent Claude gave
    /// the keys to whatever showed in the next 3 s that was no input row:
    /// after Ctrl+T, which opens nothing, a question of Claude's that came
    /// 2 s later took them from a box you were typing in, and "f2" of
    /// "ab2cd2ef2gh2…" picked its second answer (the review of that day,
    /// in a real Zed with Claude Code 2.1.330).
    fn shows_awaited_view(&self, window: &Window, cx: &App) -> bool {
        let Some((view, sent)) = self.awaited_view else {
            return false;
        };
        cx.background_executor().now().saturating_duration_since(sent) < COMMAND_ANSWER
            && self
                .message_editor
                .focus_handle(cx)
                .contains_focused(window, cx)
            && view.shows(&screen_rows(self.context.terminal.read(cx)))
    }

    /// Claude takes a message: its input row shows, and has for a moment, as
    /// it can show for a frame between two of its screens, such as before a
    /// question. A question that just came, which `screen` gets only once it
    /// settled, would take the message as its answer.
    fn claude_ready(&self, cx: &App) -> bool {
        let now = cx.background_executor().now();
        // The screen of a terminal whose `ssh` dropped, or just started
        // again, is the one from before, also its input row, until Claude
        // drew again.
        if self.terminal_waits
            || self.respawn_silent
            || self
                .respawned_at
                .is_some_and(|at| now.saturating_duration_since(at) < RESPAWN_SETTLE)
        {
            return false;
        }
        self.preview_waits_for_message(cx)
            || (self
                .prompt_since
                .is_some_and(|since| now.saturating_duration_since(since) >= SCREEN_SETTLE)
                && self.settling.is_none()
                && matches!(self.screen_now(cx), Screen::Prompt { .. }))
    }

    /// A preview takes its first message once its script waits for one,
    /// showing its hint under its input row: before that the terminal sends
    /// no bracketed paste, and the script's input would take the first line
    /// of a message for all of it.
    fn preview_waits_for_message(&self, cx: &App) -> bool {
        self.context.preview
            && !self.preview_sent
            && preview_shows_hint(&screen_rows(self.context.terminal.read(cx)))
    }

    /// What the terminal shows this moment, before it settled.
    fn screen_now(&self, cx: &App) -> Screen {
        let rows = screen_rows(self.context.terminal.read(cx));
        self.read_rows(&rows, cx)
    }

    /// [`read_screen`] of the terminal's rows, with what Claude draws dim
    /// in its input row taken for what it is, a hint in an empty row, and
    /// no text: all but the `❯` and the cell under the cursor are dim then
    /// ("\x1b[7mP\x1b[27m\x1b[2mress up to edit queued messages" in Claude
    /// Code 2.1.330's output). The sentences `is_input_placeholder` knows
    /// are three of many: 2.1.330 also shows "Message @<name>…" while you
    /// look at an agent, "Taking your message back…" and others (the
    /// review of 2026-11-21, from its binary), which read as text you left
    /// there.
    fn read_rows(&self, rows: &[String], cx: &App) -> Screen {
        let mut screen = read_screen(rows);
        if let Screen::Prompt {
            input,
            rows: prompt_rows,
            ..
        } = &mut screen
            && !input.is_empty()
        {
            let (shown, dim) = self
                .context
                .terminal
                .read(cx)
                .screen_row_dim_cells(prompt_rows.saturating_sub(2));
            if dim > 0 && shown <= dim + 2 {
                input.clear();
            }
        }
        screen
    }

    /// The tab's title is the one its attach script sets as it starts a
    /// session that didn't run.
    fn script_starts_claude(&self, cx: &App) -> bool {
        self.context.terminal.read(cx).breadcrumb_text.trim() == crate::remote::STARTING_TITLE
    }

    /// What the host says of the session's status, and since when.
    fn host_status(&self, cx: &App) -> Option<(LiveStatus, Option<SystemTime>)> {
        let id = (self.context.session_id)(cx)?;
        let live = self.context.store.read(cx).live(&id)?;
        Some((live.status, live.status_since))
    }

    /// Claude's own status says so as soon as it shows; the session's
    /// registry file covers a screen this box misreads, and one that
    /// can't tell.
    fn working(&self, cx: &App) -> bool {
        if self.context.preview {
            return false;
        }
        let host = self.host_status(cx);
        let host_working = host.is_some_and(|(status, _)| status == LiveStatus::Working);
        match &self.screen {
            // Over SSH the session's status comes seconds after the screen
            // shows it, so the screen decides while Claude's input row
            // shows and tells.
            Screen::Prompt { working: true, .. } => true,
            Screen::Prompt {
                footer_whole: true, ..
            } => false,
            // A turn that is over while its agents run in the background:
            // Claude takes a message at once, and the host says busy until
            // they ended. When the rule below came on 2026-11-19, a cut
            // footer left this to the host too: the button stayed Stop
            // and a message with a file waited for the agents (found by
            // reading the code the same day).
            Screen::Prompt {
                waits_for_agents: true,
                ..
            } => false,
            // A footer cut before "esc to interrupt" tells nothing, see
            // `footer_row_is_whole`: the host's status decides, once it
            // changed since the screen started to show work. Until then
            // it is the one from before that work, as an idle one in the
            // first moment of a turn (0.2 to 0.6 s over SSH on a test
            // instance).
            Screen::Prompt { .. } => {
                host_working || (host.is_some() && host == self.status_at_work)
            }
            _ => host_working,
        }
    }

    fn terminal_ended(&self, cx: &App) -> bool {
        self.context
            .terminal
            .read(cx)
            .task()
            .is_some_and(|task| task.status != TaskStatus::Running)
    }

    // --- Input -----------------------------------------------------------

    fn on_message_editor_event(
        &mut self,
        _: &Entity<MessageEditor>,
        event: &MessageEditorEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            MessageEditorEvent::Send => {
                self.used("send-message", Via::Key, cx);
                self.send(false, window, cx)
            }
            MessageEditorEvent::SendImmediately => {
                self.used("send-message-immediately", Via::Key, cx);
                self.send(true, window, cx)
            }
            MessageEditorEvent::Cancel => {
                self.used("escape", Via::Key, cx);
                // Escape stops Claude while it works, also with the next
                // message half written in the box, which stays; the editor
                // closed its menu, suggestion or selection with an earlier
                // Escape. While Claude is idle, the Escape of an empty box
                // goes to it as typed there, and two Escapes clear the
                // box's text as they clear Claude's own input row.
                let empty = self.message_editor.read(cx).is_empty(cx);
                // Claude shows that it works on a message a moment after it
                // took it, over SSH up to a second or two later. Once only,
                // and not before Claude's input row showed: Escape on the
                // folder trust check exits Claude.
                let just_sent = self.prompt_seen
                    && !self.escaped_after_send
                    && self
                        .submitted_at
                        .is_some_and(|submitted| submitted.elapsed() < Duration::from_secs(3));
                let now = cx.background_executor().now();
                let just_closed = self
                    .closed_at
                    .is_some_and(|closed| now.saturating_duration_since(closed) < CLOSE_SETTLE);
                if self.editing_queued.is_some() {
                    // You edit a waiting message: it stays in the box.
                    self.stop_editing_waiting(window, cx);
                } else if (self.sending.is_some() || !self.queued.is_empty())
                    && self.take_back_waiting(window, cx)
                {
                    // The next Escape goes to Claude, which works or shows a
                    // panel or question the message waited for.
                    if self.working(cx) || !matches!(self.screen, Screen::Prompt { .. }) {
                        self.kept_text = Some(self.message_editor.read(cx).text(cx));
                    }
                } else if just_closed {
                    // The second of two quick Escapes, the first of which
                    // closed what Claude showed: Claude, which works on
                    // behind it, would take this one as its stop.
                    self.hint(
                        "escape",
                        "Closed what Claude showed: Escape again stops or closes what shows now",
                        cx,
                    );
                } else if empty && self.session_list {
                    // Claude's list of sessions, as after /exit: Escape
                    // there ends the list and with it the tab (end to end
                    // on 2026-11-21), and Enter goes back to the session.
                    self.hint(
                        "escape",
                        "Escape would close this tab: Enter goes back to the session",
                        cx,
                    );
                } else if self.working(cx)
                    // With text in the box, not on a question, which the
                    // Escape would cancel: the host's status says working
                    // seconds after Claude asked, and the box settles on a
                    // question 300 ms after it came.
                    && (empty || matches!(self.screen_now(cx), Screen::Prompt { .. }))
                {
                    self.kept_text = None;
                    self.stop_claude(cx);
                } else if just_sent
                    // Also with text you typed since the Enter, which
                    // stays: the Escape is for the message on its way.
                    // Until 2026-11-21 it was the first of the two that
                    // clear that text, and over a slow connection, where
                    // Claude shows later that it works, the second cleared
                    // it and Claude went on (the review of that day). Not
                    // once that message's turn is known to be over, where
                    // the Escape is for the text.
                    && (empty
                        || (matches!(self.screen_now(cx), Screen::Prompt { .. })
                            && self.sent_turn_may_run(cx)))
                {
                    self.escaped_after_send = true;
                    self.stop_claude(cx);
                } else if empty && self.at_idle_input_row(cx) {
                    // As typed into Claude: a second one within about a
                    // second opens its list for going back to an earlier
                    // message, whose screen takes the keys as a question.
                    // Until 2026-11-21 an idle Claude got no Escape from the
                    // box, so that Escapes pressed to stop it opened no
                    // list, and two Escapes in the box did nothing: on the
                    // Mac mini that day, five pairs within 23 s, 146 to
                    // 325 ms apart. An Escape after one that stopped Claude
                    // opens no list (Claude Code 2.1.330: the one that
                    // stops doesn't count as the first of two).
                    self.write(b"\x1b", cx);
                } else if !empty && self.nothing_to_stop(cx) {
                    // The box's own text: two Escapes clear it, as they
                    // clear Claude's input row.
                    self.escape_with_text(window, cx);
                } else if self.watches(cx) {
                    // A tab that watches drops every key but Enter, and
                    // what it shows is the other tab's: also with text in
                    // the box, while Claude works on a question there,
                    // nothing of the box goes to it (until 2026-11-21 such
                    // an Escape was written into the terminal; found by
                    // reading the code in the review of that day).
                    self.hint(
                        "escape",
                        "Another tab shows this session: Enter shows it here",
                        cx,
                    );
                } else if self.prompt_seen && self.shows_what_escape_closes(cx) {
                    // Closes a panel such as /help, or cancels a question.
                    // Not before Claude ran: Escape on the folder trust check
                    // exits Claude. Also with text in the box, which stays,
                    // as the bottom row says ("Escape to close it"; since
                    // 2026-11-21, until then only an empty box sent it and
                    // the Escape did nothing), once the box settled on the
                    // question: one that came in the last 0.3 s, which you
                    // haven't seen, gets none.
                    self.closed_at = Some(now);
                    self.write(b"\x1b", cx);
                } else if self.prompt_seen && self.screen == Screen::Other {
                    // A screen the box can't read that came this moment,
                    // as while Claude draws: nothing shows to close.
                    self.hint(
                        "escape",
                        "Claude's screen changes this moment: Escape again once it shows",
                        cx,
                    );
                } else if !empty {
                    // Claude works and a question came in the last 0.3 s,
                    // which the Escape would cancel unseen.
                    self.hint(
                        "escape",
                        "Claude asks something this moment: Escape again cancels it",
                        cx,
                    );
                } else if !self.prompt_seen && self.screen == Screen::Question {
                    self.hint("escape", "Escape would exit Claude here: Ctrl+G to answer it", cx);
                } else {
                    let why = if !self.prompt_seen {
                        "Claude's input row hasn't shown yet"
                    } else {
                        "Claude's input row isn't read as idle"
                    };
                    self.no_effect("escape", why, cx);
                }
            }
            // The box of the window that sent it saved the draft, with the
            // message in its history, which this one hasn't.
            MessageEditorEvent::Edited if std::mem::take(&mut self.program_edit) => {
                self.forget_removed_files(cx);
                cx.notify();
            }
            // The draft the box just got back, which another window's box
            // may have saved anew since.
            MessageEditorEvent::Edited
                if self.restored_text.as_deref()
                    == Some(self.message_editor.read(cx).text(cx).as_str()) =>
            {
                cx.notify();
            }
            MessageEditorEvent::Edited => {
                // Yours now, also when you change it back.
                self.restored_text = None;
                // The menu shows its first match for what you typed again.
                self.menu_picked = false;
                // What you type now is the box's, whatever a key of
                // Claude's you pressed before is about to open.
                self.awaited_view = None;
                // The executor's clock, which tests move on.
                self.last_edit = Some(cx.background_executor().now());
                if self
                    .history
                    .as_ref()
                    .is_some_and(|(_, shown)| *shown != self.message_editor.read(cx).text(cx))
                {
                    self.history = None;
                }
                self.forget_removed_files(cx);
                self.schedule_draft_save(cx);
                self.raise_terminal_rows(window, cx);
                cx.notify();
            }
            _ => {}
        }
    }

    /// The tab watches the session another tab shows, until Enter: titled
    /// `claude (watching)` by `attach.sh` or `zed-term`, `pi (watching)` by
    /// `zed-term`, which shows the session's screen live meanwhile, with its
    /// note on the last line.
    fn watches(&self, cx: &App) -> bool {
        self.context
            .terminal
            .read(cx)
            .breadcrumb_text
            .trim()
            .ends_with("(watching)")
    }

    /// What the tab's screen shows. The live view of a tab that watches is
    /// Claude's screen with a note over its last row, whose rows are no
    /// input row of this tab's; the tab shows its bottom rows with the note.
    fn read_tab_screen(&self, rows: &[String], cx: &App) -> Screen {
        if self.watches(cx) {
            Screen::Other
        } else {
            self.read_rows(rows, cx)
        }
    }

    /// A tab another terminal took the session from watches it until Enter,
    /// which shows the session here again. Claude then draws its input row
    /// as in a tab that just started, which the send waits for as long.
    fn take_back_watched_session(&mut self, cx: &mut Context<Self>) {
        if self.watches(cx) {
            self.prompt_shown = false;
            self.write(b"\r", cx);
        }
    }

    /// An Enter you typed into the terminal of a tab that watches took its
    /// session back, as the tab's last row says it does: the record the
    /// sidebar shares gets it, as it gets the box's own (see `write`).
    /// Before 2026-11-19 it didn't, and the sidebar's check sent a second
    /// Enter 0.3 s after your key when the tab still watched, which reached
    /// the session once it showed here.
    fn enter_in_terminal(&mut self, cx: &mut Context<Self>) {
        if self.watches(cx) {
            crate::agent_driver::note_take_back(&self.context.terminal, cx);
        }
    }

    /// Keys for Claude. An Enter in a tab that watches takes its session
    /// back, and goes through the record the sidebar shares
    /// (`agent_driver::send_take_back`): the sidebar may have sent it just
    /// now, as you used the window, or sends it 0.3 s after your key when
    /// the tab still watches, and a second Enter would reach the session.
    /// Before 2026-11-18 only the Enter before a message went that way: the
    /// one before an Escape that stops Claude and the Enter of an empty box
    /// could be followed by the sidebar's, which sent the message Claude
    /// had just put back again, or answered its question.
    fn write(&self, bytes: &'static [u8], cx: &mut App) {
        if bytes == b"\r" && self.watches(cx) {
            crate::agent_driver::send_take_back(&self.context.terminal, cx);
            return;
        }
        self.context
            .terminal
            .update(cx, |terminal, _| terminal.input(bytes));
    }

    fn cycle_mode(&mut self, _: &CycleMode, _: &mut Window, cx: &mut Context<Self>) {
        // A tab that watches would drop the key; it shows the session here.
        if self.watches(cx) {
            self.take_back_watched_session(cx);
            self.hint_for(
                "Showing the session here: Shift+Tab again for the next mode",
                KEY_HINT,
                cx,
            );
            return;
        }
        // Claude takes Shift+Tab for its mode only at its input row: on a
        // permission question it turned the first answer into "Yes, and
        // tell Claude what to do next" with a text field, and on a question
        // of Claude's it did nothing (Claude Code 2.1.330). Until
        // 2026-11-21 the key and the mode tag did nothing there, in
        // silence.
        if self.context.preview || self.terminal_ended(cx) {
            return;
        }
        if !self.claude_ready(cx) {
            self.hint(
                "cycle-mode",
                if self.screen == Screen::Question {
                    "Claude asks something above: Ctrl+G to use Shift+Tab there"
                } else {
                    "Claude's input row isn't ready: press Shift+Tab again"
                },
                cx,
            );
            return;
        }
        if self.claude_ready(cx) && !self.context.preview {
            self.write(b"\x1b[Z", cx);
            // A footer cut to "⏵⏵" won't tell the next mode; the tag would
            // keep showing the one before.
            let rows = screen_rows(self.context.terminal.read(cx));
            if rows.iter().any(|row| Mode::cut_off_footer(row)) {
                self.last_mode = None;
                cx.notify();
            }
        }
    }

    fn history_entries(&self, cx: &App) -> Vec<String> {
        let mut entries = (self.context.session_id)(cx)
            .and_then(|id| {
                self.context
                    .store
                    .read(cx)
                    .sessions()
                    .iter()
                    .find(|session| session.id == id)
                    .map(|session| session.stats.prompts.to_vec())
            })
            .unwrap_or_default();
        // The ones sent from this box are the latest; the transcript may not
        // have them yet, or have them among older ones.
        entries.retain(|entry| !self.sent.contains(entry));
        entries.extend(self.sent.iter().cloned());
        entries.dedup();
        entries
    }

    fn previous_message(
        &mut self,
        _: &PreviousMessage,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // As in Claude, whose empty input row says "Press up to edit queued
        // messages": Up takes the messages of its queue out of it and into
        // its input row, from where they come into the box
        // (`take_claude_input`), so that the message you make of them takes
        // their place, and emptying the box withdraws them. Until
        // 2026-11-21 Up showed the box's copy from its history and Claude's
        // queue kept the message: "say only W4", taken so and sent again as
        // "say only W4 changed", reached Claude twice (the sweep that day,
        // Claude Code 2.1.330).
        if self.hand_keys_to_question(Some("up"), window, cx) {
            return;
        }
        if self.history.is_none()
            && self.message_editor.read(cx).is_empty(cx)
            && !self.watches(cx)
            && self.claude_has_queue(cx)
        {
            self.used("take-queued", Via::Key, cx);
            self.took_queued_at = Some(cx.background_executor().now());
            self.write(b"\x1b[A", cx);
            return;
        }
        let entries = self.history_entries(cx);
        let ix = match &self.history {
            Some((0, _)) => {
                self.no_effect("previous-message", "the session's first message shows", cx);
                return;
            }
            Some((ix, _)) => ix - 1,
            None => match entries.len().checked_sub(1) {
                Some(ix) => ix,
                None => {
                    self.no_effect("previous-message", "the session has no earlier message", cx);
                    return;
                }
            },
        };
        self.show_history(entries, ix, window, cx);
    }

    /// Claude holds messages in its queue: it lists them above its input
    /// row with "⎿  Queued · ctrl+x ctrl+s to send now" under them, and
    /// its empty input row says "Press up to edit queued messages". The
    /// hint alone told until 2026-11-21; Claude Code 2.1.330 shows it only
    /// while `queuedCommandUpHintCount` of its settings is under 3 (the
    /// review of that day, from its binary), and the row under the queued
    /// messages shows either way.
    fn claude_has_queue(&self, cx: &App) -> bool {
        matches!(self.screen, Screen::Prompt { .. })
            && screen_rows(self.context.terminal.read(cx))
                .iter()
                .rev()
                .take(SCREEN_ROWS)
                .any(|row| {
                    let row = row.trim_start();
                    row.strip_prefix('⎿')
                        .is_some_and(|under| under.trim_start().starts_with("Queued ·"))
                        || row.strip_prefix('❯').is_some_and(|hint| {
                            hint.trim_start_matches([' ', '\u{a0}'])
                                .starts_with("Press up to edit queued messages")
                        })
                })
    }

    fn next_message(&mut self, _: &NextMessage, window: &mut Window, cx: &mut Context<Self>) {
        if self.hand_keys_to_question(Some("down"), window, cx) {
            return;
        }
        // Not going through the history, the box is empty: Down is
        // Claude's, which selects what its footer offers ("↓ to manage"
        // its background tasks, Enter then opens them). Until 2026-11-21
        // it did nothing (sweep of that day: "1 shell" in the box's bottom
        // row and no key for it).
        let Some((ix, _)) = self.history else {
            self.key_at_input_row("down", "next-message", cx);
            return;
        };
        let entries = self.history_entries(cx);
        if ix + 1 >= entries.len() {
            self.history = None;
            self.message_editor
                .update(cx, |editor, cx| editor.clear(window, cx));
            return;
        }
        self.show_history(entries, ix + 1, window, cx);
    }

    fn show_history(
        &mut self,
        entries: Vec<String>,
        ix: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(text) = entries.get(ix).cloned() else {
            return;
        };
        let editor = self.message_editor.read(cx).editor().clone();
        editor.update(cx, |editor, cx| editor.set_text(text.as_str(), window, cx));
        self.history = Some((ix, text));
        cx.notify();
    }

    /// The box takes files from this machine: images become part of the
    /// message as the Agent Panel shows them; other files are mentioned by
    /// their path, which in an SSH session is where they go on the host
    /// when the message is sent.
    /// The project's files, as dragged from its project panel, are
    /// mentioned as @ picks them.
    fn add_project_files(
        &mut self,
        paths: Vec<ProjectPath>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Dropped while a message waits for its image, they would go with
        // that message.
        if self.sending.is_some() && self.held_keys.is_some() {
            self.show_toast(IMAGE_STILL_PASTING.into(), cx);
            return;
        }
        self.message_editor.update(cx, |editor, cx| {
            editor.insert_dragged_files(paths, Vec::new(), window, cx)
        });
    }

    fn add_files(&mut self, paths: Vec<PathBuf>, window: &mut Window, cx: &mut Context<Self>) {
        // Dropped or pasted while a message waits for its image, they would
        // go with that message.
        if self.sending.is_some() && self.held_keys.is_some() {
            self.show_toast(IMAGE_STILL_PASTING.into(), cx);
            return;
        }
        let remote = self.context.host.is_some();
        // Only files go to the host; a folder would fail the message when
        // it is sent.
        let (folders, paths): (Vec<_>, Vec<_>) = if remote {
            paths.into_iter().partition(|path| path.is_dir())
        } else {
            (Vec::new(), paths)
        };
        if !folders.is_empty() {
            self.show_toast(FOLDERS_STAY_HERE.into(), cx);
        }
        // The Agent Panel's editor drops an image it can't read in an SSH
        // project without a word; such a file goes to the host as a file.
        let (images, files): (Vec<_>, Vec<_>) = paths
            .into_iter()
            .partition(|path| is_image_path(path) && (!remote || reads_as_image(path)));
        if !images.is_empty() {
            let clipboard =
                ClipboardItem::from(ClipboardEntry::ExternalPaths(ExternalPaths(images.into())));
            self.message_editor
                .update(cx, |editor, cx| editor.paste_item(&clipboard, window, cx));
        }
        // A file larger than `remote_upload::read_upload` takes would fail
        // the message only once it is sent: on 2026-11-16 a message with a
        // long recording came back after Enter, to be sent again without it.
        let (too_large, files): (Vec<_>, Vec<_>) = files.into_iter().partition(|path| {
            remote
                && std::fs::metadata(path)
                    .is_ok_and(|metadata| metadata.len() > remote_upload::MAX_BYTES as u64)
        });
        if !too_large.is_empty() {
            self.show_toast(too_large_for_host(&too_large), cx);
        }
        if files.is_empty() {
            return;
        }
        let editor = self.message_editor.read(cx).editor().clone();
        for path in files {
            let token = mention(&path.to_string_lossy(), None);
            let name: SharedString = path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| path.to_string_lossy().into_owned())
                .into();
            editor.update(cx, |editor, cx| {
                let snapshot = editor.buffer().read(cx).snapshot(cx);
                // The text goes where the selection starts, as it replaces
                // a selection (all of a message that came back is selected).
                let start = editor
                    .selections
                    .newest_anchor()
                    .start
                    .bias_left(&snapshot);
                let needs_space = snapshot
                    .reversed_chars_at(start.to_offset(&snapshot))
                    .next()
                    .is_some_and(|char| !char.is_whitespace());
                let text = format!("{}{token} ", if needs_space { " " } else { "" });
                editor.insert(&text, window, cx);
                if remote {
                    let snapshot = editor.buffer().read(cx).snapshot(cx);
                    let token_start = start.to_offset(&snapshot) + usize::from(needs_space);
                    let range: std::ops::Range<Anchor> = snapshot.anchor_after(token_start)
                        ..snapshot.anchor_before(token_start + token.len());
                    let crease = Crease::Inline {
                        range,
                        placeholder: file_placeholder(name.clone(), path.clone()),
                        render_toggle: None,
                        render_trailer: None,
                        metadata: None,
                    };
                    editor.insert_creases([crease.clone()], cx);
                    editor.fold_creases(vec![crease], false, window, cx);
                }
            });
            if remote {
                self.local_files.push(LocalFile { path, token });
            }
        }
    }

    /// A file whose mention you deleted no longer goes to the host.
    /// What the box holds as Claude gets it, unless an image is still on its
    /// way into it. Claude gets the paths of files and folders, never what is
    /// in them, so their mentions needn't load first, as a big file on an SSH
    /// host would take long; one still loading reads as a link to its path.
    fn message_now(&self, cx: &App) -> Option<Vec<acp::ContentBlock>> {
        let path_style = self.context.project.read(cx).path_style(cx);
        self.message_editor.read(cx).draft_contents_now_without(
            |uri| mention_for_uri(uri, None, path_style).is_none(),
            cx,
        )
    }

    fn forget_removed_files(&mut self, cx: &App) {
        if self.local_files.is_empty() && self.removed_files.is_empty() {
            return;
        }
        let text = self.message_editor.read(cx).text(cx);
        let tokens: Vec<String> = self
            .local_files
            .iter()
            .chain(&self.removed_files)
            .map(|file| file.token.clone())
            .collect();
        let in_text = |file: &LocalFile| whole_mentions(&text, &file.token, &tokens).next().is_some();
        let (back, still_removed): (Vec<_>, Vec<_>) =
            std::mem::take(&mut self.removed_files).into_iter().partition(in_text);
        let (kept, removed): (Vec<_>, Vec<_>) =
            std::mem::take(&mut self.local_files).into_iter().partition(in_text);
        self.local_files = kept;
        self.local_files.extend(back);
        self.removed_files = still_removed;
        self.removed_files.extend(removed);
    }

    fn paste(&mut self, _: &Paste, window: &mut Window, cx: &mut Context<Self>) {
        if self.sending.is_some() && self.held_keys.is_some() {
            cx.stop_propagation();
            self.paste_held(cx);
            return;
        }
        // The Agent Panel's editor skips files other than images in an SSH
        // project, and adds them to the project here; both go this way.
        let Some(clipboard) = cx.read_from_clipboard() else {
            return;
        };
        let Some(ClipboardEntry::ExternalPaths(paths)) = clipboard.entries().first() else {
            return;
        };
        let paths = paths.paths().to_vec();
        let remote = self.context.host.is_some();
        if paths
            .iter()
            .all(|path| is_image_path(path) && (!remote || reads_as_image(path)))
        {
            self.used("paste-images", Via::Key, cx);
            return;
        }
        cx.stop_propagation();
        self.used("paste-files", Via::Key, cx);
        self.add_files(paths, window, cx);
    }

    /// Notes in the usage record that you did `name` in this box, with what
    /// the box and its session were like then.
    fn used(&self, name: &str, via: Via, cx: &App) {
        self.used_for(name, via, &self.text(cx), cx);
    }

    /// [`Self::used`] for a message that isn't the box's text.
    fn used_for(&self, name: &str, via: Via, text: &str, cx: &App) {
        let command = text
            .trim_start()
            .starts_with('/')
            .then(|| text.split_whitespace().next().unwrap_or_default().to_string());
        usage::action(
            name,
            via,
            serde_json::json!({
                "session": (self.context.session_id)(cx),
                "host": self.context.host,
                "folder": self.context.cwd.display().to_string(),
                "terminal": self.context.terminal.entity_id().as_u64(),
                "chars": text.chars().count(),
                "lines": text.lines().count(),
                "command": command,
                "mentions": text.matches('@').count(),
                "working": self.working(cx),
                "message_waits": self.sending.is_some(),
                "queued": self.queued.len(),
                "preview": self.context.preview,
                "screen": self.screen_name(),
                "mode": self.mode().map(Mode::short_label),
                "keys": self.keys_at,
                "claude_input_chars": self.claude_input().chars().count(),
            }),
        );
    }

    /// How the usage record names what the box read on Claude's screen.
    fn screen_name(&self) -> &'static str {
        match &self.screen {
            Screen::Prompt { .. } => "prompt",
            Screen::Question => "question",
            Screen::Other => "other",
        }
    }

    /// Notes in the usage record a key or click the box got and did nothing
    /// with, and why: every branch that leaves a key without an effect
    /// calls this, so that such keys can be counted from the record. Until
    /// 2026-11-21 they left the action's line and nothing after it, as any
    /// action whose effect shows only on Claude's screen does: the Escapes
    /// of that day that opened no list for going back couldn't be told
    /// from ones that worked.
    fn no_effect(&self, action: &str, why: &str, cx: &App) {
        usage::event(
            "no-effect",
            serde_json::json!({
                "action": action,
                "why": why,
                "session": (self.context.session_id)(cx),
                "terminal": self.context.terminal.entity_id().as_u64(),
                "screen": self.screen_name(),
                "working": self.working(cx),
                "chars": self.text(cx).chars().count(),
                "keys": self.keys_at,
            }),
        );
    }

    /// Notes in the usage record that the keys went from this tab's box to
    /// its terminal or back: as an action with `via` when you moved them,
    /// with a key (Ctrl+G) or a click, and as an event with `why` when the
    /// box did. Until 2026-11-21 the record had nothing of it: on the Mac
    /// mini that day the owner went from the box, where two Escapes did
    /// nothing, to the terminal and went back to a message there, and the
    /// record showed only the box's own keys. The keys coming from
    /// elsewhere, as when you switch tabs, leave no line.
    fn note_keys(&mut self, to: &'static str, window: &Window, cx: &App) {
        let from = self.keys_at.replace(to);
        let why = self
            .keys_why
            .take()
            .filter(|(_, at)| at.elapsed() < Duration::from_secs(1))
            .map(|(why, _)| why);
        if from.is_none() || from == Some(to) {
            return;
        }
        let name = if to == "box" { "keys-to-box" } else { "keys-to-terminal" };
        let mut fields = serde_json::json!({
            "session": (self.context.session_id)(cx),
            "terminal": self.context.terminal.entity_id().as_u64(),
            "screen": self.screen_name(),
            "working": self.working(cx),
        });
        match why {
            Some(why) => {
                fields["why"] = why.into();
                usage::event(name, fields)
            }
            None if window.last_input_was_keyboard() => usage::action(name, Via::Key, fields),
            None => usage::action(name, Via::Pointer, fields),
        }
    }

    /// Notes in the usage record that Claude's input row, which the box
    /// hides, holds text while no message of the box is on its way: text
    /// the box didn't put there, or a message of its own that Claude kept.
    /// Once for each time the row gets text. Until 2026-11-21 only the
    /// box's note told of it, on the screen: the message Claude put back
    /// that day went along in front of the next two messages, and the
    /// record had no line of it.
    fn note_text_in_claude_input(&mut self, window: &Window, cx: &App) {
        let chars = self.claude_input().chars().count();
        if chars == 0 {
            self.claude_input_noted = false;
            return;
        }
        let on_its_way = self.sending.is_some()
            || self
                .submitted_at
                .is_some_and(|submitted| submitted.elapsed() < Duration::from_secs(3));
        if self.claude_input_noted || on_its_way {
            return;
        }
        self.claude_input_noted = true;
        let terminal_has_keys = self
            .context
            .terminal_view
            .upgrade()
            .is_some_and(|view| view.read(cx).terminal_is_focused(window));
        usage::event(
            "text-in-claude-input",
            serde_json::json!({
                "session": (self.context.session_id)(cx),
                "terminal": self.context.terminal.entity_id().as_u64(),
                "chars": chars,
                "box_chars": self.text(cx).chars().count(),
                "terminal_has_keys": terminal_has_keys,
            }),
        );
    }

    // --- Sending ---------------------------------------------------------

    fn send(&mut self, immediately: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.send_message(None, immediately, window, cx);
    }

    /// Sends `text` as a message of its own, for `zed claude send`: behind
    /// the messages that wait, each by the rules of one you send. What you
    /// wrote in the box stays there. Before 2026-11-19 the command put its
    /// text in the box and pressed Enter, and a draft typed by hand was gone
    /// from the box until Ctrl+Z (`draft_send.py` of 2026-11-18).
    pub(crate) fn send_text(
        &mut self,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<()> {
        if text.trim().is_empty() {
            anyhow::bail!("no text to send; `zed claude key` presses a key such as enter");
        }
        if is_lone_bang(text) {
            anyhow::bail!("a lone \"!\" only opens Claude's shell mode; write the command behind it");
        }
        // A message that waits would be dropped there, see `send_message`.
        if self.terminal_ended(cx) {
            anyhow::bail!("the tab's terminal has ended");
        }
        if (self.prompt_shown || self.context.preview) && self.shell_in_front(cx) {
            anyhow::bail!("Claude isn't running in the tab");
        }
        self.used_for("send-message", Via::Command, text, cx);
        self.queued.push(QueuedMessage::text(text.to_string()));
        self.draft_changed.store(true, Ordering::Relaxed);
        self.schedule_draft_save(cx);
        self.send_next_queued(window, cx);
        cx.notify();
        Ok(())
    }

    /// Whether the box still holds a message it sends once Claude can take
    /// it, and whether Claude works, as the box reads the screen, for
    /// `zed claude send --wait`.
    pub(crate) fn sending_and_working(&self, cx: &App) -> (bool, bool) {
        (
            self.sending.is_some() || !self.queued.is_empty(),
            self.working(cx),
        )
    }

    /// What the box holds.
    pub(crate) fn text(&self, cx: &App) -> String {
        self.message_editor.read(cx).editor().read(cx).text(cx)
    }

    /// The note the box's bottom row shows, if any.
    pub(crate) fn note_text(&self, window: &Window, cx: &App) -> Option<String> {
        self.note(window, cx).map(|note| note.text.to_string())
    }

    /// Sends what the box holds, or `resend`, the preview's first message
    /// once Claude shows its input row or a message that waited behind
    /// another one, which leaves what the box holds meanwhile, with its
    /// images and files, for the next message.
    fn send_message(
        &mut self,
        resend: Option<QueuedMessage>,
        immediately: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // A message that is nothing but "!" is none for Claude: it only
        // puts Claude's input row into shell mode, whatever comes after
        // the Enter (Claude Code 2.1.330 in a terminal outside Zed,
        // 2026-11-22, also "!" with blanks behind it; a lone "#", "@", "&"
        // or "?" goes to the model as written, and a lone "/" runs as a
        // command that says how commands are written). It stays in the
        // box, which says why. Pasted, it stayed in Claude's hidden input
        // row, where the next message ran as a shell command (the sweep of
        // 2026-11-21); from then to 2026-11-22 it came back into the box
        // by time, a rule that also took back messages Claude had.
        if resend.is_none() && is_lone_bang(&self.text(cx)) {
            self.hint("send-message", LONE_BANG, cx);
            return;
        }
        // Also between two waiting messages, while the box waits for Claude
        // to take the one it just pasted (`queue_waiter`): a message sent
        // then went at once, ahead of the ones that waited before it
        // (found on 2026-11-18).
        // Only a message waits there. The Enter of an empty box goes to
        // Claude as ever: while its input row keeps the message the box
        // just pasted, which is what holds the next one back for up to
        // 10 s, that Enter is the one that sends it on, and from
        // 2026-11-18 to 2026-11-19 it was dropped.
        let no_message = self.message_editor.read(cx).is_empty(cx)
            && !self.message_editor.read(cx).is_pasting();
        if resend.is_none()
            && (self.sending.is_some()
                || (self.queue_waiter.is_some() && !no_message)
                || self.editing_queued.is_some())
        {
            // The Enter of the empty box while a message waits behind
            // Claude's question: the bottom row tells how to answer.
            if no_message && self.held_keys.is_none() && !immediately {
                self.hand_keys_to_question(None, window, cx);
                return;
            }
            // What you type next goes on a line of its own, as it does while
            // a new tab opens; an Enter before anything else, as a second
            // one for the message, makes none.
            if let Some(held) = &mut self.held_keys {
                if !held.is_empty() {
                    held.push('\n');
                }
            } else if let Some(blocks) = self.message_now(cx)
                && !self.message_editor.read(cx).is_empty(cx)
            {
                self.queue_message(blocks, window, cx);
            } else if !self.message_editor.read(cx).is_empty(cx) {
                // An image still lands in the box, which would go without it.
                let editor = self.message_editor.read(cx).editor().clone();
                editor.update(cx, |editor, cx| editor.insert("\n", window, cx));
                self.show_toast(
                    "An image is still loading; send this message again once it shows.".into(),
                    cx,
                );
            }
            return;
        }
        // A local tab whose Claude ended is a shell again, which would run
        // the message.
        if self.terminal_ended(cx)
            || ((self.prompt_shown || self.context.preview) && self.shell_in_front(cx))
        {
            return;
        }
        // An image dropped or pasted into the empty box a moment before is
        // still on its way in.
        if resend.is_none()
            && self.message_editor.read(cx).is_empty(cx)
            && !self.message_editor.read(cx).is_pasting()
        {
            // Enter still reaches Claude at its input row, as to send on
            // a message it kept there, and takes a watched session back.
            // While Claude asks, it hands the keys to the question and
            // goes no further (`hand_keys_to_question`); at a panel or
            // anything else the box can't read, it goes nowhere, and the
            // bottom row says where the keys go (Ctrl+G). The box's Enter
            // never confirms the answer under the cursor of a question
            // you aren't in: until 2026-11-21 it went to Claude whatever
            // it showed, and with the keys left in the box at a
            // permission question, Down and Enter ran the command (Down
            // did nothing, Enter confirmed "1. Yes"); at the folder trust
            // check they confirmed "No, exit" (Claude Code 2.1.330).
            if !immediately && self.hand_keys_to_question(None, window, cx) {
                return;
            }
            // Claude's list of sessions is no question about your work:
            // Enter there goes back to the session, as the bottom row
            // says, and nothing else of the box leads back (for a few
            // hours on 2026-11-21 this Enter went nowhere there).
            let answers = (self.context.agent)(cx) == claude_sessions::Agent::Claude
                && !self.context.preview
                && !self.watches(cx)
                && !matches!(self.screen_now(cx), Screen::Prompt { .. })
                && !is_session_list(&screen_rows(self.context.terminal.read(cx)));
            if !immediately && !answers {
                self.write(b"\r", cx);
            }
            return;
        }
        // The message is what the box holds when you press Enter; keys you
        // type right after already start the next one.
        let ready_now = match &resend {
            Some(_) => None,
            None => self.message_now(cx),
        };
        // Your Enter, for a message that isn't one that waited behind
        // another.
        let entered_at = resend.is_none().then(|| cx.background_executor().now());
        let blocks = match (resend, ready_now) {
            (Some(message), _) => {
                self.taken_plain = message.plain;
                let blocks = message.blocks;
                self.pending = Some((blocks.clone(), message.files));
                // Saved with the draft until it went, as a quit can come first.
                self.draft_changed.store(true, Ordering::Relaxed);
                // Another window's box with the same text drops it too.
                self.taken_text = serde_json::to_string(&blocks).unwrap_or_default();
                Task::ready(Ok(blocks))
            }
            (None, Some(blocks)) => {
                self.take_message(blocks.clone(), window, cx);
                Task::ready(Ok(blocks))
            }
            // An image pasted right before Enter is read once it is in the
            // box, and an image's mention once it loaded; the box takes no
            // keys until then, which would go into this message.
            // The paste has to land first: it can't insert into a read-only
            // editor, and its mention then points past the text.
            (None, None) => {
                self.held_keys = Some(String::new());
                self.held_since = Some(Instant::now());
                // An input method, such as Pinyin, would take the keys before
                // the box sees them and type them into this message.
                let editor = self.message_editor.read(cx).editor().clone();
                editor.update(cx, |editor, _| editor.set_expects_character_input(false));
                let pasting = self.message_editor.read(cx).is_pasting();
                self.send_note = Some(Note::plain(if pasting {
                    "Pasting the image…"
                } else {
                    "Loading the files…"
                }));
                cx.notify();
                let editor = self.message_editor.clone();
                cx.spawn(async move |this, cx| {
                    // An image read from a slow volume can take a while;
                    // Escape gives up on it before.
                    for _ in 0..1200 {
                        if !editor.read_with(cx, |editor, _| editor.is_pasting()) {
                            break;
                        }
                        cx.background_executor()
                            .timer(Duration::from_millis(50))
                            .await;
                    }
                    // Sent without it, the image would go into the next
                    // message.
                    if editor.read_with(cx, |editor, _| editor.is_pasting()) {
                        anyhow::bail!(
                            "the image is still loading. Send the message again once it shows in the box"
                        );
                    }
                    let now = this.update(cx, |this, cx| {
                        this.set_read_only(true, cx);
                        // The image is in; an image's mention can still load.
                        let now = this.message_now(cx);
                        if now.is_none() {
                            this.send_note = Some(Note::plain("Loading the files…"));
                            cx.notify();
                        }
                        now
                    })?;
                    if let Some(blocks) = now {
                        return Ok(blocks);
                    }
                    editor
                        .update(cx, |editor, cx| editor.draft_contents(cx))
                        .await
                })
            }
        };
        self.sending = Some(cx.spawn_in(window, async move |this, cx| {
            let outcome = async {
                let blocks = blocks.await;
                let (local_files, went_elsewhere) = this.update_in(cx, |this, window, cx| {
                    this.set_read_only(false, cx);
                    let mut went_elsewhere = false;
                    if this.pending.is_none()
                        && let Ok(blocks) = &blocks
                    {
                        // Another window's box of the session sent this same
                        // message, as its shared draft, while this one waited
                        // for its image or files: it went already.
                        went_elsewhere = this.sent_elsewhere(cx);
                        if went_elsewhere {
                            this.drop_sent_message(window, cx);
                        } else {
                            this.take_message(blocks.clone(), window, cx);
                        }
                    }
                    this.release_held_keys(window, cx);
                    if went_elsewhere {
                        this.sending = None;
                        this.send_note = None;
                        cx.notify();
                    }
                    let local_files = this
                        .pending
                        .as_ref()
                        .map(|(_, local_files)| local_files.clone())
                        .unwrap_or_default();
                    (local_files, went_elsewhere)
                })?;
                if went_elsewhere {
                    return anyhow::Ok(());
                }
                let result = async {
                    let blocks = blocks?;
                    // Claude reads images and files of a message only when a
                    // turn starts with it, not when it was queued meanwhile.
                    let has_attachments = !local_files.is_empty()
                        || blocks.iter().any(|block| {
                            matches!(
                                block,
                                acp::ContentBlock::Image(_) | acp::ContentBlock::ResourceLink(_)
                            )
                        });
                    let text = this
                        .update(cx, |this, cx| this.claude_text(blocks, local_files, cx))?
                        .await?;
                    // An agent with an extension of its own gets the message
                    // through it, not through the screen.
                    let agent = this.read_with(cx, |this, cx| (this.context.agent)(cx))?;
                    if agent.channel() == claude_sessions::Channel::Extension {
                        this.update(cx, |this, cx| {
                            this.send_note = Some(Note::plain("Sending…"));
                            // The message goes to the agent either way; the
                            // tab shows it from now on, as a send from a
                            // Claude tab that watches does.
                            this.take_back_watched_session(cx);
                            cx.notify();
                        })?;
                        // A tab that just opened waits for its agent to start.
                        let mut running = None;
                        for _ in 0..100 {
                            running = this.read_with(cx, |this, cx| {
                                let id = (this.context.session_id)(cx)?;
                                let live = this.context.store.read(cx).live(&id)?.clone();
                                Some((id, live))
                            })?;
                            if running.is_some() {
                                break;
                            }
                            cx.background_executor()
                                .timer(Duration::from_millis(100))
                                .await;
                        }
                        let Some((session_id, live)) = running else {
                            anyhow::bail!("{} isn't running", agent.label());
                        };
                        let workspace = this.read_with(cx, |this, _| {
                            this.context.host.is_some().then(|| this.context.workspace.clone())
                        })?;
                        crate::agent_driver::deliver(
                            agent,
                            workspace.as_ref(),
                            &session_id,
                            &live,
                            &text,
                            cx,
                        )
                        .await?;
                        return anyhow::Ok(text);
                    }
                    this.update(cx, |this, cx| this.take_back_watched_session(cx))?;
                    // Escape stops Claude only while it works; on a screen such
                    // as the folder trust check it would exit Claude, and on
                    // an empty input row a second one opens its list for
                    // going back.
                    // Not on a question that just came, which the Escape
                    // would cancel.
                    let interrupt = immediately
                        && this.read_with(cx, |this, cx| {
                            this.working(cx) && this.screen_now(cx) != Screen::Question
                        })?;
                    if interrupt {
                        this.update(cx, |this, cx| {
                            this.interrupted_at = Some(Instant::now());
                            this.write(b"\x1b", cx)
                        })?;
                        // Claude takes the Escape before it reads more input.
                        for _ in 0..30 {
                            cx.background_executor()
                                .timer(Duration::from_millis(100))
                                .await;
                            if !this.read_with(cx, |this, cx| this.working(cx))? {
                                break;
                            }
                        }
                        // Claude puts the message it was stopped on back into
                        // its input row a moment after it stops; it is cleared
                        // below, so that it doesn't go again with this one.
                        for _ in 0..10 {
                            if this.read_with(cx, |this, _| !this.claude_input().is_empty())? {
                                break;
                            }
                            cx.background_executor()
                                .timer(Duration::from_millis(100))
                                .await;
                        }
                    }
                    // A command goes while Claude works, as typed into
                    // Claude: only a name the box doesn't know is held
                    // until Claude is done, see `holds_command`.
                    let command = this.read_with(cx, |this, _| this.holds_command(&text))?;
                    // Claude can start working again while the message waits
                    // for the keys of the command sent before; then it waits
                    // again.
                    loop {
                    // The executor's clock, which tests move on.
                    let mut waited_since = cx.background_executor().now();
                    // When the message last waited for the one pasted
                    // before it.
                    let mut behind_one_at: Option<Instant> = None;
                    // Counted from when Claude's input row first shows in this
                    // tab, also one that attaches to a running session, whose
                    // `claude attach` can take long to start.
                    let mut started = this.read_with(cx, |this, _| this.prompt_shown)?;
                    // When the box asked Claude to draw its screen again
                    // for a paste no screen has shown, once in this wait;
                    // and the part of that paste Claude's input row
                    // shows, since when.
                    let mut asked_at: Option<Instant> = None;
                    let mut part_seen: Option<(String, Instant)> = None;
                    loop {
                        let (ready, asking, working, prompt_shown, reconnecting, unconfirmed, unshown, pasted_at, output_at) =
                            this.read_with(cx, |this, cx| {
                                (
                                    this.claude_ready(cx),
                                    this.screen == Screen::Question
                                        || this.screen_now(cx) == Screen::Question,
                                    this.working(cx),
                                    this.prompt_shown,
                                    this.terminal_waits || this.respawn_silent,
                                    // The message pasted before this one is
                                    // taken first, or the box stopped
                                    // waiting for that (`submit`).
                                    this.pasted_unconfirmed,
                                    // And some screen has shown it.
                                    this.pasted_unshown.then(|| this.unshown_paste(cx)),
                                    this.last_pasted_at,
                                    this.last_output_at,
                                )
                            })?;
                        let holding = (has_attachments || command) && working;
                        let now = cx.background_executor().now();
                        // A part of the message before this one in Claude's
                        // input row: it may still be coming in, and this
                        // one waits for it, and says so. For some hours
                        // on 2026-11-23 it went on 10 s after the box
                        // stopped waiting for a sign, whatever the row
                        // showed: behind a message of 120 lines at 250 ms
                        // and 80 kbit/s it took the half of that message
                        // in the row for someone else's text and came
                        // back with "Claude's input row holds more text
                        // than it shows" (a review, 2026-11-24).
                        match &unshown {
                            Some(UnshownPaste::Part(part)) => {
                                if part_seen.as_ref().is_none_or(|(seen, _)| seen != part) {
                                    part_seen = Some((part.clone(), now));
                                }
                            }
                            _ => part_seen = None,
                        }
                        let coming_in = part_seen.is_some();
                        // Behind a paste no screen has shown, on Claude's
                        // input row: what ends this wait is the screen
                        // Claude draws when the box asks for one, below.
                        let behind_unshown =
                            !unconfirmed && unshown.as_ref().is_some_and(|shown| *shown != UnshownPaste::OtherScreen);
                        // The message waits as long as the connection is
                        // away, Claude asks or works; Escape takes it back.
                        // The time Claude's input row gets to show counts
                        // from the end of that: until 2026-11-21 it counted
                        // through a question, and a message that had waited
                        // more than 10 s behind one came back with "Claude
                        // doesn't show its input row" the moment the
                        // question was answered (twice on a test instance
                        // that day, 12 s after the send).
                        if reconnecting || asking || holding || unconfirmed || behind_unshown {
                            waited_since = now;
                        }
                        if unconfirmed || unshown.is_some() {
                            behind_one_at = Some(now);
                        }
                        // No screen has shown the message before this one
                        // as the box wrote it, `READY_TIMEOUT` after the
                        // box stopped waiting for a sign of it: the
                        // screen the box has can be one from before that
                        // paste, so the box asks Claude for one. Ctrl+L
                        // makes Claude Code draw its whole screen again
                        // and leaves its input row and the cursor in it
                        // as they are; written behind the paste, it is
                        // answered after Claude handled the paste. Claude
                        // Code 2.1.330 in a terminal outside Zed,
                        // 2026-11-24: 1700 to 1850 bytes at its input
                        // row, empty, with text, in shell mode, with a
                        // command's menu open and in vim's two modes,
                        // and about 3000 while it works, the turn and its
                        // queue going on; nothing, or under 120 bytes, and
                        // nothing changed at a question, a permission
                        // question, the panels of /model, /effort,
                        // /config, /help and /status, the lists of
                        // /resume and Rewind and the history search. The
                        // box writes it only when its own picture is
                        // Claude's input row; where Claude shows one of
                        // the others meanwhile, no answer comes and the
                        // message comes back. Once in a wait.
                        //
                        // What was here before. From the morning of
                        // 2026-11-23 the message came back after its
                        // 10 s with "Claude hasn't shown the message
                        // before this one yet", and so did every one
                        // after it for as long as the tab lived when no
                        // screen ever showed the paste as the box wrote
                        // it: the owner's four that evening, behind a
                        // message of two images that Claude had put into
                        // its row with the last line first
                        // (`paste_pieces`). That evening's fix let it go
                        // when the 10 s were over, whatever the terminal
                        // had got: over 150 ms and 200 kbit/s shared with
                        // two other sessions the paste's echo came 21 s
                        // after it, 2 s after this message had gone into
                        // the row the box took for empty, and Claude got
                        // the two as one; and with all packets lost for
                        // 22 s a message sent again reached Claude twice
                        // (a review, 2026-11-24). The next day's rule
                        // counted only output that came 5 s or more
                        // after the paste and sent the message back
                        // without it: an idle Claude draws nothing by
                        // itself, so with the row emptied by two Escapes
                        // in another terminal 1 s after a kept paste,
                        // each try came back after 10 s, 3 times of 3,
                        // until Ctrl+G (a second review that day).
                        if behind_unshown
                            && let Some(pasted_at) = pasted_at
                            && now.saturating_duration_since(pasted_at)
                                >= CONFIRM_GIVES_UP + READY_TIMEOUT
                        {
                            let answered =
                                asked_at.zip(output_at).is_some_and(|(asked, output)| output > asked);
                            let at_rest = output_at.is_none_or(|output| {
                                now.saturating_duration_since(output) >= OTHER_TEXT_SETTLE
                            });
                            // A part that hasn't changed since the box
                            // asked stays: it is other text, as "alpha",
                            // a word of the message before, typed into
                            // the row from another terminal, which held
                            // the next message with no end (the second
                            // review, 90 s).
                            let part_stays = part_seen.as_ref().is_none_or(|(_, since)| {
                                asked_at.is_some_and(|asked| {
                                    now.saturating_duration_since(asked.max(*since)) >= ASKED_SCREEN_COMES
                                })
                            });
                            match asked_at {
                                None => {
                                    asked_at = Some(now);
                                    this.update(cx, |this, cx| {
                                        log::debug!(
                                            "claude tab {:?} box asks Claude to draw its screen again: no screen has shown its last paste",
                                            this.context.terminal.entity_id()
                                        );
                                        this.write(REDRAW, cx)
                                    })?;
                                }
                                Some(asked) if answered && at_rest && part_stays => {
                                    this.update(cx, |this, cx| {
                                        this.unshown_paste_ended(
                                            match &unshown {
                                                Some(UnshownPaste::Part(_)) => "part-of-it",
                                                _ if this.claude_input().is_empty() => "row-empty",
                                                _ => "other-text",
                                            },
                                            now.saturating_duration_since(asked),
                                            cx,
                                        );
                                        this.stop_waiting_for_last_paste(cx)
                                    })?;
                                    waited_since = now;
                                    continue;
                                }
                                Some(asked)
                                    if !answered
                                        && now.saturating_duration_since(asked) >= ASKED_SCREEN_COMES =>
                                {
                                    this.update(cx, |this, cx| {
                                        this.unshown_paste_ended(
                                            "no-answer",
                                            now.saturating_duration_since(asked),
                                            cx,
                                        )
                                    })?;
                                    anyhow::bail!(
                                        "Claude's screen doesn't answer: the connection may be down. Send this message again once it is back; Ctrl+G shows the terminal"
                                    );
                                }
                                Some(_) => {}
                            }
                        }
                        // The screen that shows the message before taken
                        // gets the time every screen gets to settle,
                        // before the row is read for what it holds: over
                        // a link that lags, what another terminal typed
                        // into the row meanwhile shows a frame later, and
                        // the message was pasted behind it ("half a
                        // sentence 2 typed in the other termisay only
                        // BOX2", 6 rounds of 9 at 150 ms and 200 kbit/s
                        // and at 250 ms and 80 kbit/s, 2026-11-23).
                        let settled = behind_one_at.is_none_or(|at| {
                            cx.background_executor().now().saturating_duration_since(at) >= SCREEN_SETTLE
                        });
                        // A Claude that started while the message waited
                        // gets the time from then, as its input row settles
                        // a moment after it first shows.
                        if prompt_shown && !started {
                            started = true;
                            waited_since = cx.background_executor().now();
                        }
                        let timeout = if started {
                            READY_TIMEOUT
                        } else {
                            STARTUP_TIMEOUT
                        };
                        if this.read_with(cx, |this, cx| this.terminal_ended(cx))? {
                            anyhow::bail!("the terminal ended");
                        }
                        // What goes there would start a new session.
                        if this.read_with(cx, |this, cx| {
                            is_session_list(&screen_rows(this.context.terminal.read(cx)))
                        })? {
                            anyhow::bail!("Claude shows its list of sessions in this tab");
                        }
                        if ready && !holding && !unconfirmed && unshown.is_none() && settled {
                            break;
                        }
                        // A panel taller than the screen, as /help in a
                        // narrow tab, hides the hint under it, and what goes
                        // there is lost.
                        let waited = cx
                            .background_executor()
                            .now()
                            .saturating_duration_since(waited_since);
                        if waited >= timeout && !asking && !holding {
                            this.read_with(cx, |this, cx| this.log_unread_screen(cx))?;
                            anyhow::bail!("Claude doesn't show its input row");
                        }
                        this.update(cx, |this, cx| {
                            let note = if reconnecting {
                                Some(Note::plain("Sends once the connection is back"))
                            } else if holding && command {
                                Some(Note::plain("Sends when Claude is done").detail(
                                    "Claude runs this command once its turn ends. It waits here until then, and the messages you send after it go after it.",
                                ))
                            } else if holding {
                                Some(Note::plain("Sends when Claude is done").detail(
                                    "Claude skips the images and files of a queued message.",
                                ))
                            } else if asking {
                                Some(Note::asking("Sends after Claude's question").detail(
                                    "Claude asks something above. Ctrl+G to answer; your message goes after it, Escape keeps it here.",
                                ))
                            } else if coming_in {
                                Some(Note::plain("Sends after the message before it").detail(
                                    "Claude's input row shows a part of the message you sent before this one: it may still be coming in over the connection. This one goes once Claude has that one, or once that part has stood there for 5 seconds; Escape keeps it here.",
                                ))
                            } else if behind_unshown || waited >= WAITING_NOTE_AFTER {
                                Some(Note::plain("Waiting for Claude…"))
                            } else {
                                // A wait this short is over before you read
                                // the note, and its row above the text made
                                // the box a row taller and back.
                                None
                            };
                            // Only when it says something else: this runs
                            // ten times a second for as long as the message
                            // waits, as behind a question nobody answers,
                            // and the window was drawn again each time.
                            if this.send_note != note {
                                this.send_note = note;
                                cx.notify();
                            }
                        })?;
                        cx.background_executor()
                            .timer(Duration::from_millis(100))
                            .await;
                    }
                    // Keys clearing a message the box took back after a stop
                    // can still be on their way, and what they leave would
                    // count as text typed into the terminal.
                    let clear_keys_left = this.read_with(cx, |this, _| this.clear_keys_left.clone())?;
                    let mut cleared = false;
                    for _ in 0..1200 {
                        if clear_keys_left.get() == 0 {
                            break;
                        }
                        cleared = true;
                        cx.background_executor()
                            .timer(Duration::from_millis(50))
                            .await;
                    }
                    for _ in 0..10 {
                        if !cleared || this.read_with(cx, |this, _| this.claude_input().is_empty())? {
                            break;
                        }
                        cx.background_executor()
                            .timer(Duration::from_millis(50))
                            .await;
                    }
                    // The keys that close Claude's menu for the command sent
                    // just before go first, or this message would cancel them.
                    let menu_keys_left = this.read_with(cx, |this, _| this.menu_keys_left.clone())?;
                    // However long ago the command went: until Claude drew a
                    // screen after its Enter, as over a slow connection, the
                    // host may not have run it yet.
                    let after_command = menu_keys_left.get() > 0
                        || this.read_with(cx, |this, cx| {
                            // Also one Claude took a moment ago: what it
                            // leads to can still come.
                            let now = cx.background_executor().now();
                            this.command_entered_at.is_some()
                                || this.command_taken_at.is_some_and(|at| {
                                    now.saturating_duration_since(at) < COMMAND_SETTLE
                                })
                        })?;
                    for _ in 0..40 {
                        if menu_keys_left.get() == 0 {
                            break;
                        }
                        cx.background_executor()
                            .timer(Duration::from_millis(50))
                            .await;
                    }
                    // Claude empties its input row as it runs the command;
                    // this message would go on after the command otherwise.
                    // Over SSH the screen can still be the one from before the
                    // command came, whose input row is empty too, so only a
                    // screen Claude drew after the command's Enter counts.
                    // Without one, the host may still run the command, as
                    // /exit, whose list of sessions would take the message.
                    let mut taken = !after_command;
                    for _ in 0..100 {
                        // Taken already, as a screen since showed Claude's
                        // input row without it, also with your text there.
                        taken |= this.read_with(cx, |this, _| {
                            this.command_entered_at.is_none() && this.menu_keys_left.get() == 0
                        })?;
                        if taken {
                            break;
                        }
                        // Only what the terminal shows now tells, not the
                        // screen the box read last, which can be the empty
                        // input row from before when the next frame, as the
                        // command's echo under Claude's menu, reads as
                        // another screen; nor an input row that still holds
                        // the command.
                        let (shown, drawn) = this.read_with(cx, |this, cx| {
                            let rows = screen_rows(this.context.terminal.read(cx));
                            (
                                this.shows_command_taken(&rows),
                                this.command_entered_at.is_some_and(|at| this.wakeups > at),
                            )
                        })?;
                        taken = drawn && shown;
                        if !taken {
                            cx.background_executor()
                                .timer(Duration::from_millis(50))
                                .await;
                        }
                    }
                    if !taken {
                        anyhow::bail!("Claude hasn't taken the command before it yet");
                    }
                    if after_command {
                        this.update(cx, |this, _| {
                            this.command_entered_at = None;
                            this.command_taken_at = None;
                        })?;
                        // Claude can empty its input row a moment before it
                        // shows what the command leads to, as /exit its list
                        // of sessions, which the screen is read for below.
                        // While it still draws, it waits on, a few times, as
                        // /compact's spinner draws all along.
                        let mut drawn = this.read_with(cx, |this, _| this.wakeups)?;
                        for _ in 0..4 {
                            cx.background_executor().timer(SCREEN_SETTLE).await;
                            let now = this.read_with(cx, |this, _| this.wakeups)?;
                            if now == drawn {
                                break;
                            }
                            drawn = now;
                        }
                    }
                    // What Claude's input row holds goes, as a message Claude
                    // put back after an interruption, so that it isn't sent
                    // with this one.
                    let mut shown_since = None;
                    let left = loop {
                        let left = this.update(cx, |this, cx| this.take_out_before_send(cx))??;
                        if !matches!(left, BeforeSend::Wait | BeforeSend::Shown) {
                            break left;
                        }
                        let now = cx.background_executor().now();
                        let shown_for = matches!(left, BeforeSend::Shown)
                            .then(|| now.saturating_duration_since(*shown_since.get_or_insert(now)));
                        // The box sends no key to a row that shows its own
                        // message: the screen may be behind a Claude that
                        // took it, and one that kept it shall keep it.
                        if shown_for.is_some_and(|shown_for| shown_for >= READY_TIMEOUT) {
                            anyhow::bail!(
                                "Claude's input row still shows the message before this one. Ctrl+G shows it: Enter there sends it, Ctrl+U clears a row of it"
                            );
                        }
                        this.update(cx, |this, cx| {
                            let note = match shown_for {
                                Some(shown_for) => (shown_for >= WAITING_NOTE_AFTER)
                                    .then(|| Note::plain("Waiting for Claude…")),
                                None => Some(Note::plain("Waits while Claude's input row changes").detail(
                                    "Someone types into Claude's input row, in another terminal or on another Mac. Your message goes once that paused for 2 seconds; Escape keeps it here.",
                                )),
                            };
                            if this.send_note != note {
                                this.send_note = note;
                                cx.notify();
                            }
                        })?;
                        cx.background_executor()
                            .timer(Duration::from_millis(100))
                            .await;
                    };
                    if let BeforeSend::Clear { rows, shell } = left {
                        this.update(cx, |this, cx| this.clear_claude_input(rows, shell, cx))?;
                        // A long message takes many keys, which would clear
                        // this one too if it went before they all did.
                        for _ in 0..1200 {
                            if clear_keys_left.get() == 0 {
                                break;
                            }
                            cx.background_executor()
                                .timer(Duration::from_millis(50))
                                .await;
                        }
                        for _ in 0..30 {
                            cx.background_executor()
                                .timer(Duration::from_millis(100))
                                .await;
                            if this.read_with(cx, |this, _| this.claude_input().is_empty())? {
                                break;
                            }
                        }
                        if !this.read_with(cx, |this, _| this.claude_input().is_empty())? {
                            anyhow::bail!(
                                "Claude's input row holds text that didn't go away. Ctrl+G shows it"
                            );
                        }
                    }
                    // The command sent just before can have changed the screen
                    // while this message waited: after /exit Claude lists its
                    // sessions, where this message would start a new one, and
                    // /help shows a panel that takes it. Claude draws its
                    // input row again after /clear.
                    for tries in 0.. {
                        let (list, prompt) = this.read_with(cx, |this, cx| {
                            let rows = screen_rows(this.context.terminal.read(cx));
                            (
                                is_session_list(&rows),
                                this.preview_waits_for_message(cx)
                                    || matches!(
                                        read_screen(&rows),
                                        Screen::Prompt { .. } | Screen::Question
                                    ),
                            )
                        })?;
                        if list {
                            anyhow::bail!("Claude shows its list of sessions in this tab");
                        }
                        if prompt {
                            break;
                        }
                        if tries >= 20 {
                            this.read_with(cx, |this, cx| this.log_unread_screen(cx))?;
                            anyhow::bail!("Claude doesn't show its input row");
                        }
                        cx.background_executor()
                            .timer(Duration::from_millis(100))
                            .await;
                    }
                    // A question that came while the message waited for
                    // the keys above: it waits behind it again, and goes
                    // once Claude's input row is back (until 2026-11-21 it
                    // came back into the box with "Claude asks something
                    // first").
                    let asks = this.read_with(cx, |this, cx| {
                        !this.context.preview && this.screen_now(cx) == Screen::Question
                    })?;
                    if !asks
                        && (!(has_attachments || command)
                            || !this.read_with(cx, |this, cx| this.working(cx))?)
                    {
                        break;
                    }
                    }
                    anyhow::Ok(text)
                }
                .await;
                this.update_in(cx, |this, window, cx| {
                    this.sending = None;
                    this.send_note = None;
                    let through_extension =
                        (this.context.agent)(cx).channel() == claude_sessions::Channel::Extension;
                    // Only after a message that went does the next one go: one
                    // that comes back into the box goes first again. One pasted
                    // into Claude's input row has to be taken first.
                    let pasted = matches!(&result, Ok(text) if !text.trim().is_empty() && !through_extension);
                    let went = match &result {
                        Ok(text) if text.trim().is_empty() || through_extension => true,
                        Ok(_) => {
                            !(this.terminal_ended(cx)
                                || this.clear_keys_left.get() > 0
                                || this.shell_in_front(cx)
                                || (!this.context.preview
                                    && this.screen_now(cx) == Screen::Question))
                        }
                        Err(_) => false,
                    };
                    match result {
                        Ok(text) if text.trim().is_empty() => {
                            // Nothing was left, such as only images that had
                            // lost their picture.
                            this.pending = None;
                        }
                        // The agent's extension has the message already;
                        // nothing goes into the terminal.
                        Ok(text) if through_extension => {
                            this.pending = None;
                            this.sent.push(text.trim().to_string());
                            this.save_draft_now(cx).detach_and_log_err(cx);
                            this.history = None;
                        }
                        // Claude never started in this local tab, or ended
                        // while the message waited: its shell would run it.
                        // The connection dropped while the message waited,
                        // or keys clearing Claude's input row still go,
                        // which would clear it too.
                        Ok(_) if this.terminal_ended(cx) || this.clear_keys_left.get() > 0 => {
                            this.bring_back(
                                "Couldn't send the message. It is back in the box.".into(),
                                window,
                                cx,
                            );
                        }
                        Ok(_) if this.shell_in_front(cx) => {
                            this.bring_back(
                                "Claude isn't running in this tab. Your message is back in the box."
                                    .into(),
                                window,
                                cx,
                            );
                        }
                        Ok(_)
                            if !this.context.preview
                                && this.screen_now(cx) == Screen::Question =>
                        {
                            this.bring_back(
                                "Claude asks something first. Your message is back in the box.".into(),
                                window,
                                cx,
                            );
                        }
                        Ok(text) => {
                            this.pending = None;
                            // What Claude shows in its input row now is this
                            // message on its way, nothing to take back.
                            this.interrupted_at = None;
                            if this.context.preview {
                                this.preview_sent = true;
                                this.preview_message = Some(text.clone());
                                this.preview_read = false;
                                this.check_preview_took(text.clone(), window, cx);
                            }
                            this.sent.push(text.trim().to_string());
                            if let Some(session_id) = (this.context.session_id)(cx) {
                                let sender = cx.entity_id();
                                let taken = std::mem::take(&mut this.taken_text);
                                let sends = cx
                                    .default_global::<SentMessages>()
                                    .0
                                    .entry(session_id)
                                    .or_default();
                                sends.push(SentMessage {
                                    sender,
                                    identity: identity_hash(&taken),
                                    text: identity_hash(&this.taken_plain),
                                    at: Instant::now(),
                                });
                                if sends.len() > SENT_MESSAGES_KEPT {
                                    sends.remove(0);
                                }
                            }
                            // Now, under the session it went to: after /clear
                            // the tab soon shows another one.
                            this.save_draft_now(cx).detach_and_log_err(cx);
                            this.history = None;
                            this.command_at_enter = entered_at.is_some_and(|entered| {
                                cx.background_executor().now().saturating_duration_since(entered)
                                    < Duration::from_secs(1)
                            });
                            this.submit(text, window, cx);
                        }
                        Err(error) => {
                            log::error!("sending to Claude failed: {error:#}");
                            this.bring_back(
                                format!("Couldn't send the message: {error:#}"),
                                window,
                                cx,
                            );
                            // The keys may have gone to Claude's panel while
                            // the message waited; they belong with it again,
                            // unless you gave them to the terminal yourself.
                            if std::mem::take(&mut this.moved_focus) {
                                this.focus_box_from_terminal(window, cx);
                            }
                        }
                    }
                    // A send that ended without a paste leaves nothing
                    // for a later one: let go behind a paste no screen
                    // had shown, this message would have gone without
                    // its Enter, and when it came back instead, as with
                    // "Claude's input row holds text that didn't go
                    // away", some later message went so (a review,
                    // 2026-11-24).
                    this.enter_after_echo = false;
                    if went && pasted {
                        this.send_next_queued_once_taken(window, cx);
                    } else if went {
                        this.send_next_queued(window, cx);
                    }
                    cx.notify();
                })
                .ok();
                anyhow::Ok(())
            }
            .await;
            outcome.log_err();
        }));
    }

    /// Whether a message is a command that waits until Claude is done.
    /// Claude Code runs some commands the moment they come while it works
    /// (`RUNS_WHILE_CLAUDE_WORKS`): those go at once, as typed into
    /// Claude. Until 2026-11-21 the box held every message starting with
    /// "/" until the turn ended: on 2026-11-13 on the Mac mini /model
    /// sent while Claude worked came back on Escape twice, and the third
    /// Escape stopped Claude to change the model.
    ///
    /// Every other command waits in the box until Claude is done, with
    /// the messages sent after it behind it (`queue_message`), so that
    /// Claude gets them in the order you sent them. Claude Code keeps such
    /// a command in its own queue until the turn's end, but takes a
    /// message sent after it into the running turn: for a few hours on
    /// 2026-11-21 the box sent every command it knew at once, and a
    /// message sent after /clear ended in the conversation that /clear
    /// then dropped (the review of that day, Claude Code 2.1.330; the
    /// same order with /compact and /context). A name that is no command,
    /// as "/co", waits too: Claude's menu, open as the Enter comes, takes
    /// its first match, which Escape can't close while Claude works
    /// ("/co" pasted with Enter during a turn ran as /copy at its end).
    /// A path, as "/home/you/x.log look at this", is no command: Claude
    /// queues it as a message.
    fn holds_command(&self, text: &str) -> bool {
        command_name(text).is_some_and(|name| {
            !is_side_question(text) && !RUNS_WHILE_CLAUDE_WORKS.contains(&name)
        })
    }

    /// The command sent last counts as taken once a screen Claude drew after
    /// its Enter shows its input row without the command, a question or its
    /// list of sessions. Text in the row afterwards, which you typed into
    /// the terminal or Claude put back, is no command a message waits for.
    fn note_command_taken(&mut self, cx: &App) {
        let Some(at) = self.command_entered_at else {
            return;
        };
        if self.wakeups <= at {
            return;
        }
        let rows = screen_rows(self.context.terminal.read(cx));
        if self.shows_command_taken(&rows) {
            self.command_entered_at = None;
            self.command_taken_at = Some(cx.background_executor().now());
        }
    }

    /// Whether `rows` show that Claude took the command sent last: its input
    /// row no longer holding the command (empty, or with your own text), a
    /// question, or its list of sessions. /exit always leads away from the
    /// input row, so for it only the list counts: the empty input row that
    /// shows a moment before the list would let a message follow /exit into
    /// the list.
    fn shows_command_taken(&self, rows: &[String]) -> bool {
        let leaves = leaves_for_session_list(&self.command_text);
        match read_screen(rows) {
            Screen::Prompt { input, .. } => {
                !leaves && without_spaces(&input) != without_spaces(&self.command_text)
            }
            Screen::Question => true,
            Screen::Other => is_session_list(rows),
        }
    }

    /// A message the preview's script didn't read comes back into the box,
    /// and the next one goes to the preview again; so does one it read when
    /// Claude then didn't start.
    fn check_preview_took(&mut self, text: String, window: &mut Window, cx: &mut Context<Self>) {
        let title_at_send = self.context.terminal.read(cx).breadcrumb_text.trim().to_string();
        self.preview_check = cx.spawn_in(window, async move |this, cx| {
            // The script titles the tab `claude` once it read the message,
            // and Claude, which it starts then, gives its own title soon
            // after: any other title tells the message was read.
            let started = cx.background_executor().now();
            // The 3 s count once the script waits for a message: one typed
            // ahead into a new tab goes before the script drew its input
            // row, and waits in the terminal until the script reads it.
            let mut ready_at = None;
            let mut read = false;
            loop {
                let Ok((waiting, title, at_shell, ready)) = this.read_with(cx, |this, cx| {
                    let terminal = this.context.terminal.read(cx);
                    let title = terminal.breadcrumb_text.trim().to_string();
                    let ready = preview_shows_hint(&screen_rows(terminal));
                    (
                        this.context.preview && this.preview_sent,
                        title,
                        this.shell_in_front(cx),
                        ready,
                    )
                }) else {
                    return;
                };
                if ready && ready_at.is_none() {
                    ready_at = Some(cx.background_executor().now());
                }
                if !waiting {
                    return;
                }
                read |= title == "claude" || title != title_at_send;
                // The script opens an old background session, which takes no
                // message: the box sends it again once Claude's input row
                // shows, and it is the draft until then.
                if title == PREVIEW_ATTACH_TITLE {
                    this.update(cx, |this, cx| {
                        if this.resend_preview_message.is_none()
                            && let Some(message) = this.preview_message.take()
                        {
                            this.resend_preview_message = Some(message);
                            this.save_draft_now(cx).detach_and_log_err(cx);
                        }
                    })
                    .ok();
                }
                // Claude has it once the script gave it to a session it
                // started, which its title tells; a quit or a closed tab then
                // doesn't bring it back as the draft, which would send it
                // twice. Until then, as while the script looks for an old
                // background job, it is the draft (`claude` only tells the
                // script read it), and Claude's own title tells nothing, as
                // `claude attach` gives one too.
                let delivered = title == PREVIEW_SENT_TITLE;
                if delivered {
                    let newly = this
                        .update(cx, |this, _| !std::mem::replace(&mut this.preview_read, true))
                        .unwrap_or(false);
                    if newly {
                        this.update(cx, |this, cx| this.save_draft_now(cx).detach_and_log_err(cx))
                            .ok();
                    }
                }
                // Claude didn't start: the script says so in the tab, titles
                // it so and waits for the message again. Or the Claude it
                // started ended before its input row showed, as at the trust
                // question of a folder, and the tab is a shell again.
                if read && (title == PREVIEW_NOT_STARTED_TITLE || at_shell) {
                    break;
                }
                let now = cx.background_executor().now();
                let waited = now.saturating_duration_since(started);
                let unread = match ready_at {
                    Some(ready) => now.saturating_duration_since(ready) >= PREVIEW_READ_TIMEOUT,
                    // The script never got to read it.
                    None => waited >= STARTUP_TIMEOUT,
                };
                if !read && unread {
                    break;
                }
                // Until Claude's input row shows, which ends the preview.
                if waited >= STARTUP_TIMEOUT {
                    return;
                }
                cx.background_executor()
                    .timer(Duration::from_millis(100))
                    .await;
            }
            this.update_in(cx, |this, window, cx| {
                // A message sent after it waits for the preview to take this
                // one; it comes back too, after this one.
                this.cancel_send(window, cx);
                this.preview_sent = false;
                this.preview_message = None;
                // Back in the box, so no more to send again, nor a second
                // copy of it in the draft.
                this.resend_preview_message = None;
                this.preview_read = false;
                let empty = this.message_editor.read(cx).is_empty(cx);
                let editor = this.message_editor.read(cx).editor().clone();
                editor.update(cx, |editor, cx| {
                    if empty {
                        editor.set_text(text.as_str(), window, cx);
                        editor.select_all(&editor::actions::SelectAll, window, cx);
                    } else {
                        editor.move_to_beginning(&editor::actions::MoveToBeginning, window, cx);
                        editor.insert(&format!("{text}\n"), window, cx);
                    }
                });
                this.draft_changed.store(true, Ordering::Relaxed);
                let message = if read {
                    "Claude didn't start, see the tab. Your message is back in the box."
                } else {
                    "The preview didn't get the message. It is back in the box."
                };
                this.show_toast(message.into(), cx);
                cx.notify();
            })
            .ok();
        });
    }

    fn set_read_only(&self, read_only: bool, cx: &mut App) {
        let editor = self.message_editor.read(cx).editor().clone();
        editor.update(cx, |editor, _| editor.set_read_only(read_only));
    }

    /// Takes the message out of the box, see `pending`.
    fn take_message(
        &mut self,
        blocks: Vec<acp::ContentBlock>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let local_files = std::mem::take(&mut self.local_files);
        self.removed_files.clear();
        self.pending = Some((blocks, local_files));
        self.draft_changed.store(true, Ordering::Relaxed);
        self.taken_text = self.draft_identity(cx);
        self.taken_plain = self.message_editor.read(cx).text(cx);
        self.kept_text = None;
        self.clear_box(window, cx);
    }

    /// Takes what the box holds as a message that goes once the ones before
    /// it went: at the end, or back in its place after you edited it.
    fn queue_message(
        &mut self,
        blocks: Vec<acp::ContentBlock>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let message = QueuedMessage {
            blocks,
            files: std::mem::take(&mut self.local_files),
            plain: self.message_editor.read(cx).text(cx),
        };
        self.removed_files.clear();
        let place = self
            .editing_queued
            .take()
            .map_or(self.queued.len(), |place| place.min(self.queued.len()));
        self.queued.insert(place, message);
        self.kept_text = None;
        self.clear_box(window, cx);
        self.draft_changed.store(true, Ordering::Relaxed);
        self.schedule_draft_save(cx);
        self.send_next_queued(window, cx);
        cx.notify();
    }

    /// [`Self::send_next_queued`] once Claude took the message the box just
    /// pasted, its input row empty or Claude at work, at most 10 s: pasted
    /// before, the next message would join this one in Claude's input row,
    /// as its Enter is still on the way (seen over SSH right after a
    /// reconnect, where three waiting messages went as one).
    fn send_next_queued_once_taken(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.queued.is_empty() {
            return;
        }
        self.queue_waiter = Some(cx.spawn_in(window, async move |this, cx| {
            for round in 0..100 {
                cx.background_executor()
                    .timer(Duration::from_millis(100))
                    .await;
                // The screen right after the paste can still show the input
                // row from before it.
                if round < 2 {
                    continue;
                }
                let taken = this.update(cx, |this, cx| {
                    !this.pasted_unconfirmed
                        && match this.screen_now(cx) {
                            Screen::Prompt { working, input, .. } => working || input.is_empty(),
                            // A question or panel: the next one waits for it
                            // by its own rules.
                            _ => true,
                        }
                });
                match taken {
                    Ok(true) => break,
                    Ok(false) => {}
                    Err(_) => return,
                }
            }
            this.update_in(cx, |this, window, cx| {
                this.queue_waiter = None;
                this.send_next_queued(window, cx);
            })
            .ok();
        }));
    }

    /// Sends the first waiting message once nothing is on its way, unless
    /// you edit the one that goes next.
    fn send_next_queued(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.sending.is_some()
            || self.queue_waiter.is_some()
            || self.queued.is_empty()
            || self.editing_queued == Some(0)
        {
            return;
        }
        let next = self.queued.remove(0);
        if let Some(place) = &mut self.editing_queued {
            *place = place.saturating_sub(1);
        }
        self.send_message(Some(next), false, window, cx);
    }

    /// Puts a waiting message back into the box for you to edit: `None`
    /// for the one on its way, else its place in `queued`. On Enter it goes
    /// back where it was.
    fn edit_waiting(&mut self, place: Option<usize>, window: &mut Window, cx: &mut Context<Self>) {
        if self.editing_queued.is_some() {
            return;
        }
        match place {
            None => {
                if self.sending.is_none() {
                    return;
                }
                self.cancel_send(window, cx);
                self.editing_queued = Some(0);
            }
            Some(place) if place < self.queued.len() => {
                let message = self.queued.remove(place);
                self.pending = Some((message.blocks, message.files));
                self.restore_pending(window, cx);
                self.editing_queued = Some(place);
            }
            Some(_) => return,
        }
        self.draft_changed.store(true, Ordering::Relaxed);
        self.schedule_draft_save(cx);
        window.focus(&self.message_editor.focus_handle(cx), cx);
        cx.notify();
    }

    /// Escape while you edit a waiting message: it stays in the box as your
    /// draft, and the ones behind it go on.
    fn stop_editing_waiting(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.editing_queued.take().is_some() {
            self.send_next_queued(window, cx);
            cx.notify();
        }
    }

    /// Takes back every waiting message, the one on its way first, into the
    /// box in the order they would have gone, so that none goes behind your
    /// back: Escape, the × button, an Escape in the terminal. Tells whether
    /// anything came back.
    ///
    /// A command joins no other text: Claude takes what follows a command's
    /// name as its input. When a command is among what waits, or in the
    /// box, only the message next to go comes back, alone and into an
    /// empty box, as when you click its row to edit it (`edit_waiting`):
    /// the others wait behind it, and Enter puts it back in its place.
    /// With text in the box nothing comes back. Until 2026-11-21 a command
    /// that waited and the message after it came back as one text
    /// ("/context", an empty line, "say only W3"), and Enter sent that:
    /// Claude ran /context with the message as its input, and the message
    /// never arrived (the second review of that day, Claude Code 2.1.330).
    /// Since that day a command waits in the box with the messages after
    /// it whenever Claude works, so the two meet often.
    fn take_back_waiting(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let box_text = self.message_editor.read(cx).text(cx);
        let command_waits = (self.sending.is_some() && command_name(&self.taken_plain).is_some())
            || self
                .queued
                .iter()
                .any(|message| command_name(&message.plain).is_some());
        if command_waits || command_name(&box_text).is_some() {
            if !box_text.is_empty() || self.editing_queued.is_some() {
                return false;
            }
            self.queue_waiter = None;
            let next = self.sending.is_none().then_some(0);
            self.edit_waiting(next, window, cx);
            return self.editing_queued.is_some();
        }
        self.editing_queued = None;
        self.queue_waiter = None;
        let queued = std::mem::take(&mut self.queued);
        if !queued.is_empty() {
            let (mut blocks, mut files) = self.pending.take().unwrap_or_default();
            for message in queued {
                if !blocks.is_empty() {
                    blocks.push(acp::ContentBlock::Text(acp::TextContent::new("\n\n")));
                }
                blocks.extend(message.blocks);
                files.extend(message.files);
            }
            self.pending = Some((blocks, files));
            if self.sending.is_none() {
                self.restore_pending(window, cx);
            }
        }
        self.cancel_send(window, cx);
        self.draft_changed.store(true, Ordering::Relaxed);
        cx.notify();
        true
    }

    /// What you typed while the tab opened, see `ClaudeSidebar::type_ahead`.
    pub(crate) fn type_ahead(
        &mut self,
        text: &str,
        send: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // After a draft the box got back, on a line of its own, and you send
        // the two once you saw them together.
        let had_text = !self.message_editor.read(cx).is_empty(cx);
        let text = if had_text {
            format!("\n{text}")
        } else {
            text.to_string()
        };
        let editor = self.message_editor.read(cx).editor().clone();
        editor.update(cx, |editor, cx| editor.insert(&text, window, cx));
        if send && !had_text {
            self.send(false, window, cx);
        }
    }

    /// Claude is idle at its input row, this moment, in a tab that shows
    /// it: an Escape then stops nothing and cancels nothing, and Claude
    /// does with it what it does with one typed there. Two of them open
    /// its list for going back, or clear the text its input row holds,
    /// which the box's bottom row tells of ("Text waits in Claude's
    /// input"). From the fix of 2026-11-21 until the sweep of the same day
    /// the Escape went only when that row read as empty and not in the 3 s
    /// after a send: with text there, as a grey suggestion of Claude's
    /// reads too, two Escapes did nothing again, and after the one Escape
    /// that goes right after a send (`just_sent`) the next ones were
    /// dropped for the rest of the 3 s.
    fn at_idle_input_row(&self, cx: &App) -> bool {
        self.prompt_seen
            && !self.context.preview
            && !self.watches(cx)
            && !self.working(cx)
            && (self.context.agent)(cx) == claude_sessions::Agent::Claude
            && matches!(self.screen_now(cx), Screen::Prompt { .. })
    }

    /// No message waits, and Claude neither works nor shows a question or
    /// a panel: Escape and Ctrl+C then stop and close nothing, and act on
    /// the box's text as they act on the text of Claude's own input row.
    fn nothing_to_stop(&self, cx: &App) -> bool {
        self.editing_queued.is_none()
            && self.sending.is_none()
            && self.queued.is_empty()
            && !self.working(cx)
            && (matches!(self.screen, Screen::Prompt { .. })
                || !self.prompt_seen
                || self.session_list
                || self.watches(cx))
    }

    /// In Claude's own input row the first Escape says "esc again to
    /// clear" and a second one within about a second clears the text
    /// (Claude Code 2.1.330). The box does the same with its own text,
    /// which Undo brings back. Until 2026-11-21 an Escape with text in the
    /// box of an idle Claude did nothing: 11 of them in the Mac mini's
    /// usage record from 2026-11-14 to 2026-11-21, as four within 0.7 s on
    /// 2026-11-18 at 22:47:44 before the character was deleted by hand.
    fn escape_with_text(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.composing(cx) {
            self.no_effect("escape", "the input method is composing", cx);
            return;
        }
        if self.stopped_just_now(cx) {
            self.stop_key_at = Some(cx.background_executor().now());
            self.hint(
                "escape",
                "Claude stopped: Escape again in a moment clears the text",
                cx,
            );
            return;
        }
        let now = cx.background_executor().now();
        let again = self
            .clear_armed_at
            .take()
            .is_some_and(|armed| now.saturating_duration_since(armed) <= ESCAPE_AGAIN);
        if again {
            self.clear_text(window, cx);
        } else {
            self.clear_armed_at = Some(now);
            self.hint_for("Esc again to clear", ESCAPE_AGAIN, cx);
        }
    }

    /// An input method composes in the box, as Pinyin with letters typed
    /// and no word chosen yet (the editor's marked text). While it does,
    /// the keys that clear text leave the box alone: on a Mac a key the
    /// input method doesn't take comes back to Zed and runs its binding
    /// with the letters still in the box, which isn't empty then, so
    /// Ctrl+C would clear the letters and the text before them, and
    /// Ctrl+U the line (read in gpui_macos's window.rs on 2026-11-21;
    /// whether Pinyin hands these keys back wasn't tried on a Mac).
    fn composing(&self, cx: &App) -> bool {
        self.message_editor
            .read(cx)
            .editor()
            .read(cx)
            .text_highlights(editor::HighlightKey::InputComposition, cx)
            .is_some_and(|(_, composed)| !composed.is_empty())
    }

    /// The tab shows something of Claude's that an Escape closes or
    /// cancels: a question or a panel the box settled on, or a screen it
    /// can't read that has shown for a second, as Claude's transcript or
    /// a panel too tall for a narrow tab ("Claude shows something
    /// above"). A screen it can't read that came this moment is as likely
    /// Claude drawing, with nothing to close: on 2026-11-21, after the
    /// Enter of a message with a reply at once and four Ctrl+C about
    /// 450 ms apart, one of them met such a screen, went to Claude as the
    /// Escape that closes a panel, and the bottom row said "Closed what
    /// Claude showed: …" with nothing closed (the second review of that
    /// day, in a real Zed).
    fn shows_what_escape_closes(&self, cx: &App) -> bool {
        match self.screen {
            Screen::Question => true,
            Screen::Other => self.unread_since.is_some_and(|since| {
                cx.background_executor().now().saturating_duration_since(since) >= UNREAD_SETTLE
            }),
            Screen::Prompt { .. } => false,
        }
    }

    /// The message the box sent in the last 3 s may be on its way to a
    /// turn Claude doesn't show yet, so that a key with text in the box is
    /// for stopping it. It isn't once the box saw that turn: Claude's
    /// screen showed work since the send and its idle input row again
    /// (`sent_turn_over`), or the host, which said idle at the send, says
    /// idle since another moment (a reply that came before the screen
    /// showed any work). Nor after a command, which may complete at once
    /// with no turn at all, as /clear or /model with a name; one that
    /// works, as /compact, shows it.
    ///
    /// For some hours on 2026-11-21 the 3 s counted from the Enter
    /// whatever Claude did since: after a reply within them, "oops" typed
    /// and Escape pressed to clear it, the first Escape went to the idle
    /// Claude as a stop and the next two fell into the second after a
    /// stop, three Escapes that did nothing and said nothing (the second
    /// review of that day, in a real Zed).
    fn sent_turn_may_run(&self, cx: &App) -> bool {
        if self.sent_command || self.sent_turn_over {
            return false;
        }
        match (self.status_at_send, self.host_status(cx)) {
            (Some(at_send), Some(now)) => !(now != at_send && now.0 == LiveStatus::Idle),
            _ => true,
        }
    }

    /// An Escape or Ctrl+C of the box went to stop Claude in the last
    /// second: the ones that follow are pressed to stop it too, and text
    /// you wrote is never cleared by keys you pressed to stop Claude (the
    /// owner's rule, which comes before what Claude Code does: it clears
    /// its input row on the third of three Escapes and on the second of
    /// two Ctrl+C while it works). They neither clear the box nor count
    /// as the first of the two Escapes that do, and the bottom row says
    /// "Claude stopped: Escape again in a moment clears the text" (until
    /// the second review of 2026-11-21 it said nothing: with Escape
    /// every 0.29 s, the second to the fifth did nothing without a
    /// word). Each such key is one more of the run and starts the second
    /// again, so the run ends a second after its last key: counted from
    /// the key that stopped Claude alone, the fourth of four Ctrl+C
    /// 0.3 s apart came just after the second and cleared the draft at
    /// once (end to end on 2026-11-22). On 2026-11-21, for some
    /// hours, three Escapes 300 ms apart, four 150 ms apart, or two
    /// Ctrl+C 150 ms apart while Claude worked stopped it and cleared the
    /// draft in the box (the review of that day, in a real Zed).
    fn stopped_just_now(&self, cx: &App) -> bool {
        self.stop_key_at.is_some_and(|stopped| {
            cx.background_executor().now().saturating_duration_since(stopped) < STOP_REPEATS
        })
    }

    /// Empties the box as you would, so that Undo brings the text back,
    /// which the bottom row says.
    fn clear_text(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.history = None;
        let editor = self.message_editor.read(cx).editor().clone();
        editor.update(cx, |editor, cx| editor.clear(window, cx));
        let undo = ui::text_for_action(&editor::actions::Undo, window, cx)
            .unwrap_or_else(|| "Undo".to_string());
        self.hint_for(format!("Cleared: {undo} brings it back"), KEY_HINT, cx);
    }

    /// Ctrl+C in the box. Claude Code 2.1.330 stops its turn on one Ctrl+C
    /// while it works and leaves the text of its input row; idle, it
    /// clears that text, and at an empty input row says "Press Ctrl-C
    /// again to exit" and ends on a second one within about a second,
    /// which for a session in a tab leaves the session. So the box's
    /// Ctrl+C is its Escape wherever that stops or closes something,
    /// clears the box's text at once while Claude is idle, and at an empty
    /// box of an idle Claude sends nothing and says so. Until 2026-11-21
    /// the Mac's Ctrl+C in the box was Zed's `menu::Cancel`, which closes
    /// a notification, and Claude got nothing (found by reading the
    /// keymap).
    fn interrupt(&mut self, _: &Interrupt, window: &mut Window, cx: &mut Context<Self>) {
        let empty = self.message_editor.read(cx).is_empty(cx);
        let just_sent = self.prompt_seen
            && !self.escaped_after_send
            && self
                .submitted_at
                .is_some_and(|submitted| submitted.elapsed() < Duration::from_secs(3));
        // The second of two quick keys, the first of which closed what
        // Claude showed, is for that too, as the Escape there.
        let just_closed = self.closed_at.is_some_and(|closed| {
            cx.background_executor().now().saturating_duration_since(closed) < CLOSE_SETTLE
        });
        // In the 3 s after a send the first one stops Claude, as Escape,
        // also with text typed since, unless that message's turn is known
        // to be over.
        let stops_sent = just_sent && (empty || self.sent_turn_may_run(cx));
        let idle = !stops_sent && !just_closed && self.nothing_to_stop(cx);
        if idle && !empty && self.composing(cx) {
            self.no_effect("ctrl-c", "the input method is composing", cx);
        } else if idle && !empty && self.stopped_just_now(cx) {
            self.used("ctrl-c", Via::Key, cx);
            self.stop_key_at = Some(cx.background_executor().now());
            self.hint(
                "ctrl-c",
                "Claude stopped: Ctrl+C again in a moment clears the text",
                cx,
            );
        } else if idle && !empty {
            self.used("ctrl-c", Via::Key, cx);
            self.clear_text(window, cx);
        } else if idle && self.at_idle_input_row(cx) {
            self.used("ctrl-c", Via::Key, cx);
            self.hint(
                "ctrl-c",
                "Ctrl+C not sent: Claude is idle, and two would exit it",
                cx,
            );
        } else {
            let editor = self.message_editor.clone();
            self.on_message_editor_event(&editor, &MessageEditorEvent::Cancel, window, cx);
        }
    }

    /// A key Claude takes for itself, whatever its input row holds, goes
    /// to it as typed into its terminal: Ctrl+O, Ctrl+T, Ctrl+R, Ctrl+L,
    /// Ctrl+X Ctrl+K, Alt+P, Alt+T, Alt+O, and Down at an empty input row
    /// (see "Keys" in DESIGN.md). The view such a key opens (`view`) takes
    /// the keys once it shows, also with text in the box
    /// (`shows_awaited_view`). Until 2026-11-21 the box bound none of
    /// them: on the Mac Ctrl+O did nothing, Ctrl+R opened Zed's recent
    /// projects, Ctrl+T and Ctrl+L were the editor's keys and Alt+P typed
    /// "π" (found by reading the keymap; Claude's side drawn in a terminal
    /// outside Zed).
    fn key_for_claude(&mut self, keys: &str, view: Option<ClaudeView>, cx: &mut Context<Self>) {
        if (self.context.agent)(cx) != claude_sessions::Agent::Claude {
            cx.propagate();
            return;
        }
        self.used_for("key-for-claude", Via::Key, keys, cx);
        if !self.claude_takes_key("key-for-claude", view, cx) {
            return;
        }
        self.awaited_view = view.map(|view| (view, cx.background_executor().now()));
        // What an earlier key was told no longer holds.
        self.flash = None;
        self.context.terminal.update(cx, |terminal, _| {
            for key in keys.split(' ') {
                if let Some(keystroke) = gpui::Keystroke::parse(key).log_err() {
                    terminal.try_keystroke(&keystroke, true);
                }
            }
        });
    }

    /// A key of Claude's own goes while Claude's input row shows, this
    /// moment, idle or working, where Claude takes it for what its name
    /// says; and Ctrl+O also in the transcript it opened, which it closes.
    /// On a question, a panel or any other screen nothing goes and the
    /// bottom row says why, as for Shift+Tab: there the key is the
    /// screen's, not the input row's. Claude Code 2.1.330 declines its
    /// question on Alt+P, Alt+T, Alt+O and Alt+M (their Escape) and types
    /// the letter; on 2026-11-21, for some hours, Alt+P or Alt+O pressed
    /// in the box while Claude asked cancelled the question, with a draft
    /// in the box or without ("Declined to answer Claude's questions"; the
    /// review of that day, in a real Zed), where the Mac had typed "π"
    /// before.
    fn claude_takes_key(
        &mut self,
        action: &str,
        view: Option<ClaudeView>,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.terminal_ended(cx) {
            return false;
        }
        if self.context.preview || !self.prompt_seen {
            self.hint(action, "Claude doesn't run in this tab yet", cx);
            return false;
        }
        // A tab that watches drops every key but Enter.
        if self.watches(cx) {
            self.hint(action, "Another tab shows this session: Enter shows it here", cx);
            return false;
        }
        let rows = screen_rows(self.context.terminal.read(cx));
        let closes_its_view =
            view == Some(ClaudeView::Transcript) && ClaudeView::Transcript.shows(&rows);
        match read_screen(&rows) {
            Screen::Prompt { .. } => true,
            _ if closes_its_view => true,
            Screen::Question => {
                self.hint(action, "Claude asks something above: the key wasn't sent", cx);
                false
            }
            Screen::Other => {
                self.hint(action, "Claude doesn't show its input row: the key wasn't sent", cx);
                false
            }
        }
    }

    /// Down at an empty box is Claude's at its input row, read this
    /// moment, as the Enter of an empty box is: on a question or a panel
    /// you aren't in, the box's keys answer nothing, and an arrow or
    /// Enter hands the question the keys (`hand_keys_to_question`).
    /// Left, Claude's key for its view of its sessions, stays the
    /// editor's: in a tab that view is Claude's list of sessions, where
    /// the tab loses its session and Escape closes the tab (end to end
    /// on 2026-11-21), so the box's Escape isn't sent there and only its
    /// Enter leads back; the sidebar is that view.
    fn key_at_input_row(&mut self, keys: &str, action: &str, cx: &mut Context<Self>) {
        if self.context.preview
            || !self.prompt_seen
            || matches!(self.screen_now(cx), Screen::Prompt { .. })
        {
            self.key_for_claude(keys, Some(ClaudeView::BackgroundTasks), cx);
        } else {
            self.no_effect(action, "Claude doesn't show its input row", cx);
        }
    }

    /// Claude takes what its input row holds as the text to search for and
    /// puts the message you choose in its place. The box's text can't go
    /// along, and the chosen message would come into a box that holds
    /// another, so the search starts from an empty box.
    fn search_history(&mut self, _: &SearchHistory, _: &mut Window, cx: &mut Context<Self>) {
        if self.message_editor.read(cx).is_empty(cx) {
            self.key_for_claude("ctrl-r", Some(ClaudeView::HistorySearch), cx);
        } else {
            self.hint(
                "search-history",
                "Ctrl+R searches Claude's history from an empty box",
                cx,
            );
        }
    }

    /// Tells in the bottom row why a key did nothing, and notes it in the
    /// usage record (`no_effect`).
    fn hint(&mut self, action: &str, text: &'static str, cx: &mut Context<Self>) {
        self.no_effect(action, text, cx);
        self.hint_for(text, KEY_HINT, cx);
    }

    fn hint_for(
        &mut self,
        text: impl Into<SharedString>,
        shown_for: Duration,
        cx: &mut Context<Self>,
    ) {
        self.flash = Some(text.into());
        self.clear_flash = cx.spawn(async move |this, cx| {
            cx.background_executor().timer(shown_for).await;
            this.update(cx, |this, cx| {
                this.flash = None;
                cx.notify();
            })
            .ok();
        });
        cx.notify();
    }

    fn stop_claude(&mut self, cx: &mut App) {
        self.stop_key_at = Some(cx.background_executor().now());
        self.note_stop();
        // A tab that watches would drop the Escape; Enter shows the session
        // here first.
        if self.watches(cx) {
            self.write(b"\r", cx);
        }
        self.write(b"\x1b", cx);
    }

    fn note_stop(&mut self) {
        self.interrupted_at = Some(Instant::now());
        self.stop_took_effect_at = None;
        // What Claude puts back now is the stopped message, which must not go
        // again.
        self.confirming = Task::ready(());
        self.pasted_unconfirmed = false;
        self.pasted_unshown = false;
        self.last_pasted.clear();
        self.sent_unshown = None;
        self.still_in_row = false;
        // A command's keys that close Claude's menu don't go any more, and
        // no message waits for them.
        self.menu_keys_left.set(0);
    }

    /// An Escape or Ctrl+C typed into the terminal went to Claude, which
    /// stops if it works and puts the message back into its input row, as
    /// after an Escape in the box; a message waiting in the box comes back
    /// into it, as the box's own first Escape brings it back.
    fn stop_key_in_terminal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Claude shows that it works a moment after it took a message, over
        // SSH a second or two later, as for an Escape in the box.
        let just_sent = self.prompt_seen
            && self
                .submitted_at
                .is_some_and(|submitted| submitted.elapsed() < Duration::from_secs(3));
        let working = self.working(cx);
        if !working && !just_sent {
            return;
        }
        // Also at a menu Claude shows for its input row, as "/he" typed
        // there after Ctrl+G, where the key may only close the menu: a stop
        // taken for none would send a waiting message after the one Claude
        // put back, while one too many only brings the waiting message back
        // into the box.
        if !working {
            // Once only, as for an Escape in the box: a second Escape at an
            // idle Claude would open its list for going back.
            self.escaped_after_send = true;
        }
        self.note_stop();
        self.take_back_waiting(window, cx);
    }

    /// Text in Claude's input row, which the box hides, comes out of it
    /// when the box knows where it came from, an event of this box with a
    /// short time in which the text is expected: Claude puts the message
    /// it was stopped on there (10 s; it comes back selected, so that a new
    /// message you start typing takes its place), the message you went
    /// back to with its list for going back or picked in its search
    /// (`REWOUND_COMES`), the messages of its queue on Up (the same), and
    /// you leave text there yourself when the keys come back to the box
    /// from this tab's terminal, after Ctrl+G or a click there
    /// (`TYPED_THERE_COMES`; what the row held before the keys went there
    /// isn't yours). It comes into the box when the box is empty, with the
    /// cursor at its end, and into the box's history (Up) when the box
    /// holds text, which stays as it is; the bottom row says so then.
    ///
    /// Text from anywhere else stays where it is, and the box's note tells
    /// of it ("Text waits in Claude's input"): someone may be typing it,
    /// in a terminal attached to the session outside Zed or on another
    /// Mac. For some hours on 2026-11-21 any text that stood there for a
    /// second was taken: half a sentence typed with a pause in a plain
    /// terminal (`claude attach`) went into this box, and Claude got the
    /// other half (the review of that day). A message you send still goes
    /// alone, see [`Self::take_out_before_send`].
    ///
    /// Until 2026-11-21 only the stopped message was taken, and other
    /// text stayed with the next message following it after a space:
    /// after going back to an earlier message on the Mac mini that day, the message written next reached
    /// Claude with that one before it, and the one after the next going
    /// back with both.
    ///
    /// The message is taken as it was sent, from the session's last
    /// messages and the ones sent from this box, as Claude wraps its rows
    /// its own way and shows only part of a tall one; text the box doesn't
    /// know is taken as the rows show it, and stays in Claude's input row
    /// when Claude shows only a part of it ("↓ 21 more" in the rule).
    /// Not while a message of the box is on its way, nor while you use
    /// Claude's own input row after Ctrl+G, which shows then.
    fn take_claude_input(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let input = self.claude_input().to_string();
        if input.is_empty() {
            self.last_taken = None;
            return;
        }
        let in_terminal = self
            .context
            .terminal_view
            .upgrade()
            .is_some_and(|view| view.read(cx).shows_hidden_rows(window, cx));
        if self.sending.is_some()
            || self.pasted_unconfirmed
            || self.clear_keys_left.get() > 0
            || self.menu_keys_left.get() > 0
            || self.command_entered_at.is_some()
            || self.shows_last_command()
            || self.watches(cx)
            || in_terminal
            || self.last_taken.as_deref() == Some(input.as_str())
        {
            return;
        }
        let Some(after) = self.input_expected(&input, cx) else {
            return;
        };
        let stopped = after == "stop";
        let known = self.known_message(&input, cx);
        let found = known.is_some();
        let message = match known {
            Some(message) => message,
            None if self.claude_input_shows_whole(cx) => input.clone(),
            None => return,
        };
        // Rows out of view need clearing too; wrapped lines take more
        // than one.
        let rows = input
            .lines()
            .count()
            .max(message.lines().count() + message.chars().count() / 30);
        self.interrupted_at = None;
        self.rewind_shown = None;
        self.took_queued_at = None;
        self.keys_back = None;
        self.last_taken = Some(input.clone());
        self.clear_claude_input(rows, input.starts_with('!'), cx);
        let empty = self.message_editor.read(cx).is_empty(cx);
        usage::event(
            "claude-input-taken",
            serde_json::json!({
                "session": (self.context.session_id)(cx),
                "terminal": self.context.terminal.entity_id().as_u64(),
                "chars": message.chars().count(),
                "known": found,
                "into_box": empty,
                "after": after,
            }),
        );
        if !empty {
            if !self.sent.contains(&message) {
                self.sent.push(message);
            }
            // Until 2026-11-21 it went without a word: text typed into
            // Claude's own input row after Ctrl+G, with a draft in the
            // box, was gone when the keys came back (the review of that
            // day).
            self.show_toast(
                "The text in Claude's input row is in the history. Up brings it back.".into(),
                cx,
            );
            return;
        }
        let editor = self.message_editor.read(cx).editor().clone();
        editor.update(cx, |editor, cx| {
            editor.set_text(message.as_str(), window, cx);
            if stopped {
                editor.select_all(&editor::actions::SelectAll, window, cx);
            } else {
                editor.move_to_end(&editor::actions::MoveToEnd, window, cx);
            }
            editor.skip_cursor_animation();
        });
    }

    /// Why text in Claude's input row is expected now, for the usage
    /// record: an event of this box put it there a moment ago, see
    /// [`Self::take_claude_input`]. Each of the times ends as soon as the
    /// screen tells that nothing came, so that what someone types into
    /// the row afterwards, in another terminal or on another Mac, is not
    /// taken for it:
    ///
    /// * After a stop, only a message the session or this box knows,
    ///   which the stopped message and the queued ones are, and only
    ///   until a second after the stop took effect (`PUT_BACK_COMES`).
    ///   Until 2026-11-22 any text in the 10 s after a stop counted: after
    ///   a stop of a turn that ran a tool, where Claude puts nothing back,
    ///   "hello from the other termi" typed in another terminal 2.5 s
    ///   later went into this box, and Claude got "nal, say only OT3" (the
    ///   second review).
    /// * After Claude's list for going back or its search, until Claude's
    ///   input row shows again holding what it held before, for 0.3 s
    ///   (`SCREEN_SETTLE`, for a frame that comes in two parts): Claude
    ///   draws the message in the first frame after the list. Until then
    ///   the 3 s ran on after a list closed with Escape.
    /// * After Up for Claude's queue, once the queue's rows above the
    ///   input row are gone: Claude draws the messages in the frame that
    ///   takes them out of the queue.
    /// * After the keys came back from this tab's terminal, for 2 s, as
    ///   what you typed there shows a moment later over SSH: nothing on
    ///   the screen tells your text from another's in that time.
    fn input_expected(&self, input: &str, cx: &App) -> Option<&'static str> {
        let now = cx.background_executor().now();
        let within = |at: Instant, time: Duration| now.saturating_duration_since(at) <= time;
        if self
            .interrupted_at
            .is_some_and(|stopped| stopped.elapsed() <= Duration::from_secs(10))
            && self
                .stop_took_effect_at
                .is_none_or(|at| within(at, PUT_BACK_COMES))
            && self.known_message(input, cx).is_some()
        {
            Some("stop")
        } else if self
            .rewind_shown
            .as_ref()
            .is_some_and(|(shown_at, before)| within(*shown_at, REWOUND_COMES) && input != *before)
            && self.rewind_gone_at.is_none_or(|at| within(at, SCREEN_SETTLE))
        {
            Some("rewind")
        } else if self.took_queued_at.is_some_and(|at| within(at, REWOUND_COMES))
            && !self.claude_has_queue(cx)
        {
            Some("queue")
        } else if self
            .keys_back
            .as_ref()
            .is_some_and(|(at, before)| within(*at, TYPED_THERE_COMES) && input != *before)
        {
            Some("typed-there")
        } else {
            None
        }
    }

    /// Claude's input row shows all it holds: of a message taller than it
    /// allows, about half the screen, Claude shows a part and says in the
    /// rules around it how many rows are out of view ("↓ 21 more", Claude
    /// Code 2.1.330, 45 rows pasted in a terminal outside Zed on 2026-11-21).
    fn claude_input_shows_whole(&self, cx: &App) -> bool {
        !screen_rows(self.context.terminal.read(cx))
            .iter()
            .any(|row| is_rule(row) && row.contains(" more ") && row.contains(['↑', '↓']))
    }

    /// Claude's input row still shows the command sent just before, whose
    /// Enter went already, as over SSH: nothing to take out, and the next
    /// message goes as it is.
    fn shows_last_command(&self) -> bool {
        self.submitted_at
            .is_some_and(|submitted| submitted.elapsed() < Duration::from_secs(10))
            && self.sent.last().is_some_and(|last| {
                last.starts_with('/') && without_spaces(last) == without_spaces(self.claude_input())
            })
    }

    /// You wrote something in the box since it opened; a draft it got back
    /// then is kept in the database anyway.
    pub(crate) fn holds_text(&self, cx: &App) -> bool {
        let editor = self.message_editor.read(cx);
        self.pending.is_some()
            || !self.queued.is_empty()
            || self.undelivered_preview_message().is_some()
            || self.held_keys.as_deref().is_some_and(|held| !held.is_empty())
            || (!editor.is_empty(cx) && self.restored_text.as_deref() != Some(&editor.text(cx)))
    }

    /// The preview's message until Claude started with it, or the box sent
    /// it again once Claude's input row showed.
    fn undelivered_preview_message(&self) -> Option<&str> {
        self.resend_preview_message.as_deref().or_else(|| {
            (self.context.preview && !self.preview_read)
                .then_some(self.preview_message.as_deref())
                .flatten()
        })
    }

    fn claude_input(&self) -> &str {
        match &self.screen {
            Screen::Prompt { input, .. } => input,
            _ => "",
        }
    }

    /// What Claude's input row holds, as it was sent: one of the session's
    /// last messages or of the ones sent from this box, or several in a
    /// row, which Claude puts back on lines of their own when you stop it
    /// or take its queue back. Before 2026-11-21 only the last ten sent
    /// from this box counted, so a message sent from another Mac's box
    /// stayed in Claude's input row after a stop here.
    fn known_message(&self, input: &str, cx: &App) -> Option<String> {
        let waiting = without_spaces(input);
        let entries = self.history_entries(cx);
        (0..entries.len()).rev().find_map(|end| {
            (1..=5.min(end + 1)).find_map(|count| {
                let run = &entries[end + 1 - count..=end];
                let joined: String = run.iter().map(|sent| without_spaces(sent)).collect();
                // Claude's input row shows only the last rows of a message
                // taller than it allows, about half the screen.
                let shows_its_end = waiting.chars().count() >= 40 && joined.ends_with(&waiting);
                (joined == waiting || shows_its_end).then(|| run.join("\n"))
            })
        })
    }

    /// Before a message goes, what Claude's input row still holds comes out
    /// of it, so that the message goes alone, whoever put the text there:
    /// it is kept in the box's history (Up), which the bottom row says for
    /// text the box didn't expect, and the rows to clear are returned.
    /// Not while someone types there: text the box knows nothing of that
    /// changed within `TYPING_THERE` holds the message back, as half a
    /// sentence typed in another terminal or on another Mac would be cut
    /// off.
    fn take_out_before_send(&mut self, cx: &mut Context<Self>) -> Result<BeforeSend> {
        let input = self.claude_input().to_string();
        if input.is_empty() || self.shows_last_command() {
            return Ok(BeforeSend::Empty);
        }
        let expected = self.input_expected(&input, cx);
        // The message the box pasted last, which no screen showed taken
        // and no stop brought back: Claude may have it by now, on a screen
        // that lags, or have kept it. Until 2026-11-23 the box cleared it
        // out of the row and said "The text in Claude's input row is in
        // the history": 5 times in about 14 sends over slow links when
        // Claude had the message and nothing was there to take out (a
        // review in a real Zed), and a message Claude kept would have gone
        // from its row unsent.
        if expected.is_none() && self.row_shows_last_pasted(&input) {
            return Ok(BeforeSend::Shown);
        }
        let now = cx.background_executor().now();
        if expected.is_none()
            && self
                .claude_input_changed_at
                .is_some_and(|changed| now.saturating_duration_since(changed) < TYPING_THERE)
        {
            return Ok(BeforeSend::Wait);
        }
        let known = self.known_message(&input, cx);
        // Clearing the rows that show would leave the rest, for this
        // message to follow.
        if known.is_none() && !self.claude_input_shows_whole(cx) {
            anyhow::bail!(
                "Claude's input row holds more text than it shows. Ctrl+G shows it: send or clear it there first"
            );
        }
        usage::event(
            "claude-input-taken",
            serde_json::json!({
                "session": (self.context.session_id)(cx),
                "terminal": self.context.terminal.entity_id().as_u64(),
                "chars": input.chars().count(),
                "known": known.is_some(),
                "into_box": false,
                "after": "send",
            }),
        );
        let message = known.unwrap_or_else(|| input.clone());
        let rows = input
            .lines()
            .count()
            .max(message.lines().count() + message.chars().count() / 30);
        if !self.sent.contains(&message) {
            self.sent.push(message);
        }
        if expected.is_none() {
            self.show_toast(
                "The text in Claude's input row is in the history. Up brings it back.".into(),
                cx,
            );
        }
        self.interrupted_at = None;
        self.rewind_shown = None;
        self.took_queued_at = None;
        self.keys_back = None;
        Ok(BeforeSend::Clear {
            rows,
            shell: input.starts_with('!'),
        })
    }

    /// The menu of commands catches up with what you type a moment later,
    /// and an Enter before that would take the first command of the list it
    /// showed for less, as /add-dir for "/clear". A command typed in full
    /// that takes no input goes as typed, as in Claude, unless you moved
    /// through the menu.
    fn sends_typed_command(&self, cx: &App) -> bool {
        let Some(name) = self.typed_command_name(cx) else {
            return false;
        };
        // A command typed in full goes as typed also when it takes an
        // input: Claude runs it on Enter, opening its own dialog for one
        // (/add-dir, /effort). Also one the menu doesn't list, as Claude's
        // aliases such as /cost, which the menu would replace with its first
        // command.
        let capabilities = self.session_capabilities.read();
        let commands = capabilities.available_commands();
        commands.iter().any(|command| command.name == name)
            || (!name.is_empty()
                && !name.contains(char::is_whitespace)
                && !commands.iter().any(|command| command.name.starts_with(&name)))
    }

    /// The menu shows for a word starting with "/" that isn't the message's
    /// first, as a path ("look in /tmp") or a command's input ("/add-dir
    /// /tmp"), and you didn't move through it: Enter sends the message as
    /// written, as in Claude, where only Tab takes the menu's first entry.
    /// Until 2026-11-21 Enter took the first entry, a fuzzy match, in the
    /// word's place and sent that: "look in /tmp" reached Claude as "look
    /// in /autocompact", "/add-dir /tmp" as "/add-dir /autocompact" (the
    /// sweep that day).
    fn sends_typed_slash_word(&self, cx: &App) -> bool {
        if self.menu_picked {
            return false;
        }
        let editor = self.message_editor.read(cx).editor().read(cx);
        if !editor.has_visible_completions_menu() {
            return false;
        }
        let snapshot = editor.buffer().read(cx).snapshot(cx);
        let cursor = editor.selections.newest_anchor().head().to_offset(&snapshot);
        let mut before = snapshot.reversed_chars_at(cursor);
        let mut word_start = None;
        for character in before.by_ref() {
            if character.is_whitespace() {
                break;
            }
            word_start = Some(character);
        }
        word_start == Some('/') && before.any(|character| !character.is_whitespace())
    }

    /// The command name the box holds as "/name" while the menu shows,
    /// unless you moved through the menu.
    fn typed_command_name(&self, cx: &App) -> Option<String> {
        if self.menu_picked {
            return None;
        }
        let editor = self.message_editor.read(cx);
        if !editor.editor().read(cx).has_visible_completions_menu() {
            return None;
        }
        let text = editor.text(cx);
        text.trim().strip_prefix('/').map(str::to_string)
    }

    /// Ctrl+U clears a row of Claude's input, and joins it with the one
    /// above when it is empty already.
    /// Ctrl+U for each row. Claude takes many keys that come at once for a
    /// paste and doesn't run them, so they go a few at a time. In shell
    /// mode (`shell`, the row starts with "!") a Backspace follows, which
    /// leaves that mode once the row is empty: after a lone "!" from the
    /// box Claude's input row stayed in shell mode, and the next message,
    /// "say only SH1", ran as a shell command (the sweep of 2026-11-21).
    fn clear_claude_input(&mut self, rows: usize, shell: bool, cx: &mut Context<Self>) {
        let left = self.clear_keys_left.clone();
        left.set(left.get() + rows * 2 + 2);
        let terminal = self.context.terminal.downgrade();
        cx.spawn(async move |_, cx| {
            while left.get() > 0 {
                let count = left.get().min(CLEAR_KEYS_AT_ONCE);
                let last = count == left.get();
                if terminal
                    .update(cx, |terminal, _| {
                        terminal.input(vec![0x15; count]);
                        if last && shell {
                            terminal.input(vec![0x7f]);
                        }
                    })
                    .is_err()
                {
                    left.set(0);
                    return;
                }
                left.set(left.get() - count);
                cx.background_executor().timer(CLEAR_KEYS_GAP).await;
            }
        })
        .detach();
    }

    /// Pastes the message into Claude's input row and presses Enter. Claude
    /// may keep it there instead of taking the Enter: for one of nothing
    /// but image files' paths, while it reads the files
    /// ([`names_images`], `PASTING`), and Enter goes again then, once a
    /// screen shows the message whole in the row; no other message
    /// reaches it with an image file's name whole (`paste_pieces`). A
    /// lone "!", which only puts its input row into shell mode, is never
    /// pasted (`send_message`). A command such as "/co" would run Claude's
    /// first match from its menu, so the menu closes first, while Claude
    /// is idle.
    ///
    /// The box never takes a message back because time passed, and types
    /// nothing into Claude's input row but the message and its Enter.
    /// When the row still shows the message `CONFIRM_GIVES_UP` after the
    /// paste, the bottom row says so, for as long as the row shows it
    /// (`still_in_row`). The next message is pasted only once a screen
    /// has shown this one (`pasted_unshown`), and not while the row shows
    /// it ([`BeforeSend::Shown`]); it sends no key to a row that shows
    /// the box's own message. Until
    /// 2026-11-22 a row that showed the message for 0.8 s with the screen
    /// at rest for 0.3 s got a second Enter, and one that still showed it
    /// 3 s later, at rest for 1 s, sent the message back into the box
    /// ("Claude didn't take the message. It is back in the box."), as for
    /// a lone "!" on 2026-11-21, which went along with the next message
    /// and now stays in the box.
    /// Over a link with 150 ms of delay and 200 kbit/s (netem) a message
    /// of 120 lines showed in the row 0.8 to 1.5 s after it went, and the
    /// terminal then got nothing for 2.8 to 4.7 s, while Claude had taken
    /// the message 0.43 s after it went: the box took the gap for a
    /// screen at rest, pressed Enter on that old screen every time, and
    /// in 2 runs of 10 took the message back; the next message went
    /// joined to it, and Claude got the long one twice. Time and quiet
    /// tell nothing of how old a screen is. A mark typed behind the
    /// Enter, whose echo proves a screen newer than the Enter, was built
    /// and dropped that day: taking it out again removed text typed into
    /// the session from another terminal, and held the next message for
    /// 8.6 to 10.5 s (a review in a real Zed).
    ///
    /// Whether Claude took the message is read from a screen newer than
    /// the paste: over a connection whose screen lags, the one the box
    /// reads right after it wrote is still the one from before. The
    /// message counts as taken once it showed in Claude's input row and
    /// is gone, Claude starts to work, the conversation shows it one more
    /// time than before (as Claude's queue does while it works), or the
    /// session's transcript has it. For some hours on 2026-11-21 the box
    /// decided at once ("works" on the screen from before the paste) or
    /// after 0.3 s (an empty input row, also from before).
    fn submit(&mut self, text: String, window: &mut Window, cx: &mut Context<Self>) {
        log::debug!(
            "claude tab {:?} box sends {text:?}",
            self.context.terminal.entity_id()
        );
        // The time from "send-message" to this line is how long the message
        // waited in the box.
        usage::event(
            "message-submitted",
            serde_json::json!({
                "session": (self.context.session_id)(cx),
                "terminal": self.context.terminal.entity_id().as_u64(),
                "chars": text.chars().count(),
            }),
        );
        if text.trim() == "/model" {
            self.picking_model = true;
        }
        // An image file's whole path is no command, though it starts as
        // one: Claude makes "[Image #1]" of it.
        let command = text.trim_start().starts_with('/') && !names_images(&text);
        // The preview's input is zsh's, which takes Escape and Enter as
        // Alt+Enter, a new line.
        let close_menu = command && !self.context.preview && !self.working(cx);
        self.submitted_at = Some(Instant::now());
        let menu_keys_left = self.menu_keys_left.clone();
        menu_keys_left.set(if close_menu { 2 } else { 0 });
        self.escaped_after_send = false;
        self.sent_command = command;
        self.worked_since_send = false;
        self.sent_turn_over = false;
        self.status_at_send = self
            .host_status(cx)
            .filter(|(status, _)| *status == LiveStatus::Idle);
        // A command has its own wait, which the message after it keeps
        // (`command_entered_at`), and the preview its own check
        // (`check_preview_took`).
        self.pasted_unconfirmed = !command && !self.context.preview;
        self.pasted_unshown = self.pasted_unconfirmed;
        self.last_pasted = if self.pasted_unconfirmed {
            without_spaces(&text)
        } else {
            String::new()
        };
        self.sent_unshown = None;
        self.still_in_row = false;
        // A message goes with a space at its end, which Claude drops when
        // it takes the message. What stands right before the cursor decides
        // what Claude's Enter does: after a backslash it starts a new line,
        // and after a word that opens one of Claude's lists (":hea" its
        // emoji, a mention its files) it takes the list's first entry. In
        // both cases the message stayed in Claude's input row, changed, and
        // the next one went joined to it (the sweep of 2026-11-21, Claude
        // Code 2.1.330: "say only B1\" and "say only B2" reached Claude as
        // one message, "say only CO1 :hea" as "say only CO1 ❤️" before the
        // next). After a space the Enter sends: pasted so in a terminal
        // outside Zed, both reached Claude as written. A command keeps its
        // own way, with Escape closing Claude's menu, and the preview's
        // input is zsh's.
        let pasted = if command || self.context.preview || text.ends_with(' ') {
            text.clone()
        } else {
            format!("{text} ")
        };
        // Claude drops the Enter of such a message, see `names_images`.
        let names_images = !command && !self.context.preview && names_images(&pasted);
        self.last_pasted_names_images = names_images;
        self.last_pasted_at = Some(cx.background_executor().now());
        // A command has its own keys, and the preview its own input.
        let enter_after_echo =
            std::mem::take(&mut self.enter_after_echo) && !command && !self.context.preview;
        self.last_pasted_without_enter = enter_after_echo;
        self.context.terminal.update(cx, |terminal, _| {
            for piece in paste_pieces(&pasted) {
                terminal.paste(piece);
            }
            if !close_menu && !enter_after_echo {
                terminal.input(b"\r".as_slice());
            }
        });
        // A message after this one waits for a screen drawn after this
        // command's Enter; after another message, nothing more.
        self.command_entered_at = (command && !close_menu).then_some(self.wakeups);
        self.command_text = text.trim().to_string();
        self.command_taken_at = None;
        let sent = without_spaces(&text);
        let preview = self.context.preview;
        let shown_before = self.shown_as_message(&sent, cx);
        let transcript_before = self.in_transcript(text.trim(), cx);
        let working_before = matches!(self.screen_now(cx), Screen::Prompt { working: true, .. });
        let wakeups_before = self.wakeups;
        let tab = self.context.terminal.entity_id();
        self.confirming =
            cx.spawn_in(window, async move |this, cx| {
                if close_menu {
                    for key in [b"\x1b".as_slice(), b"\r".as_slice()] {
                        cx.background_executor().timer(MENU_KEY_GAP).await;
                        let written = this.update(cx, |this, cx| {
                            this.write(key, cx);
                            if key == b"\r" {
                                this.command_entered_at = Some(this.wakeups);
                            }
                        });
                        menu_keys_left.set(menu_keys_left.get().saturating_sub(1));
                        if written.is_err() {
                            menu_keys_left.set(0);
                            return;
                        }
                    }
                }
                // The preview has its own check (`check_preview_took`).
                if preview {
                    return;
                }
                let started = cx.background_executor().now();
                // When Claude's input row first showed the message,
                // whether the screen showed Claude checking a pasted
                // image's path since the paste, and whether Enter went
                // again for the message.
                let mut seen_at: Option<Instant> = None;
                let mut pasting_seen = false;
                let mut entered_again = false;
                // The terminal's output so far, and when more last came:
                // while it comes, the screen may not have caught up.
                let mut drawn = (wakeups_before, started);
                // The box stopped waiting for a sign: from then on it only
                // looks for one, and presses no Enter.
                let mut gave_up = false;
                loop {
                    let look = this.update_in(cx, |this, window, cx| {
                        let rows = screen_rows(this.context.terminal.read(cx));
                        let screen = this.read_rows(&rows, cx);
                        let question = screen == Screen::Question;
                        let (prompt, working, input, broken) = match screen {
                            Screen::Prompt {
                                working,
                                input,
                                rows: prompt_rows,
                                ..
                            } => (
                                true,
                                working,
                                without_spaces(&input),
                                ends_with_empty_line(&rows, prompt_rows),
                            ),
                            _ => (false, false, String::new(), false),
                        };
                        let as_images = names_images
                            && !row_shows(&input, &sent)
                            && shows_only_images(&input);
                        // A message without its Enter is there for good
                        // also with text behind it, as what another
                        // terminal types within a moment of the paste:
                        // "say only VI1 zzz" counted as other text, the
                        // box said nothing for 3 to 5 s and then "Text
                        // waits in Claude's input", and Enter in the
                        // empty box sent the two as one (2 tries of 4 in
                        // a review, 2026-11-24).
                        let in_row = as_images
                            || row_shows(&input, &sent)
                            || (this.last_pasted_without_enter && input.starts_with(&sent));
                        ConfirmLook {
                            // Nothing stands before it; of a message
                            // taller than the row shows, its end.
                            alone: as_images
                                || (sent.ends_with(&input)
                                    && (input == sent || input.chars().count() >= 40)),
                            other_text: prompt
                                && !input.is_empty()
                                && !in_row
                                && !sent.contains(&input),
                            terminal_has_keys: this
                                .context
                                .terminal_view
                                .upgrade()
                                .is_some_and(|view| view.read(cx).terminal_is_focused(window)),
                            prompt,
                            working,
                            question,
                            in_row,
                            as_images,
                            broken,
                            pasting: rows.iter().any(|row| row.contains(PASTING)),
                            shown: this.shown_as_message(&sent, cx),
                            in_transcript: this.in_transcript(text.trim(), cx),
                            wakeups: this.wakeups,
                        }
                    });
                    let Ok(look) = look else {
                        return;
                    };
                    let now = cx.background_executor().now();
                    if look.wakeups != drawn.0 {
                        drawn = (look.wakeups, now);
                    }
                    let quiet_for = now.saturating_duration_since(drawn.1);
                    // Each of these is a screen, or a transcript, newer
                    // than the paste. Once Claude worked on the message,
                    // what its input row holds is the message put back
                    // after a stop, which must not go again.
                    // The input row has to show for the message to be
                    // gone from it: a frame the link cut in two, with the
                    // lower rule and no upper one, is no screen of Claude's
                    // (2 of 40 runs over a lagging link, 2026-11-22). A
                    // command leads to a panel, which hides the row, and
                    // so can a message: a question that shows where
                    // Claude was idle at the paste comes from it, also
                    // when no screen showed the message in the row.
                    let taken = look.in_transcript > transcript_before
                        || (look.question && !working_before)
                        || ((look.prompt || command)
                            && !look.in_row
                            && (seen_at.is_some()
                                || (look.prompt && look.working && !working_before)
                                || look.shown > shown_before));
                    if (taken || look.in_row) && seen_at.is_none() {
                        this.update(cx, |this, _| this.pasted_unshown = false).ok();
                    }
                    // In the terminal the message is before your eyes, and
                    // the keys are yours.
                    if taken {
                        this.update(cx, |this, _| this.last_pasted.clear()).ok();
                    }
                    if taken || look.terminal_has_keys {
                        break;
                    }
                    // After the 5 s the box only looks on, less often.
                    let mut tick = Duration::from_millis(100);
                    pasting_seen |= look.pasting;
                    if look.in_row {
                        let seen = *seen_at.get_or_insert(now);
                        // Claude drops the Enter that comes while it reads
                        // the image files a paste names: Enter goes once
                        // more for a message of nothing but such paths
                        // (`names_images`), the one kind the box pastes
                        // with the names whole, once a screen shows it
                        // whole in the row and is at rest, however late,
                        // as that message never goes without it; and for
                        // one the screen showed that read for (`PASTING`).
                        // For no other message:
                        // until 2026-11-22 it went for every message the
                        // row showed for `KEPT_AFTER` with the screen at
                        // rest, also on a screen from before Claude took
                        // the message, where it lands on whatever Claude
                        // shows by then; and from then to 2026-11-23 only
                        // after `PASTING`, which the box never read for
                        // "./review-img4.png" and five more forms: none
                        // of the six was sent (a review in a real Zed).
                        let looked = !gave_up
                            && pasting_seen
                            && now.saturating_duration_since(seen) >= KEPT_AFTER;
                        // And for a command whose Escape and Enter Claude
                        // read as one key, a line break: the command stays
                        // in the row with an empty line behind it, a row
                        // that only those keys make, and Enter runs it
                        // (`ends_with_empty_line`). Until 2026-11-22 the
                        // Enter by time covered that; without it "/effort"
                        // stayed unsent, once, on a machine with six test
                        // windows at work (2026-11-23). On a screen at
                        // rest, as the others: an Enter that came for a
                        // frame on its way would confirm what the panel
                        // offers.
                        let line_broken = command && look.broken;
                        // And for a message that went without its Enter
                        // (`enter_after_echo`), once the row shows it
                        // alone: with text before it, it stays there,
                        // unsent, and the bottom row says where it is.
                        let echoed = enter_after_echo && look.alone;
                        if !entered_again
                            && !look.working
                            && !look.pasting
                            && (line_broken
                                || (names_images && !enter_after_echo)
                                || (looked && !enter_after_echo)
                                || echoed)
                            && quiet_for >= SCREEN_SETTLE
                        {
                            // The usage record tells how often this
                            // Enter goes, and with the transcript's time
                            // of the message, whether Claude had the
                            // message by then: one that only counts as
                            // naming an image, as "the file is called
                            // shot.png", went at the first Enter 16 times
                            // of 16 when the paste and the Enter came to
                            // Claude in two pieces (a review, 2026-11-23).
                            let why = if line_broken {
                                "line-break"
                            } else if echoed {
                                "echo-first"
                            } else if names_images {
                                "names-images"
                            } else {
                                "pasting-seen"
                            };
                            let row = if line_broken {
                                "command-and-empty-line"
                            } else if look.as_images {
                                "images"
                            } else {
                                "message"
                            };
                            let after_ms = now.saturating_duration_since(started).as_millis() as u64;
                            let quiet_ms = quiet_for.as_millis() as u64;
                            let written = this.update(cx, |this, cx| {
                                this.write(b"\r", cx);
                                this.last_pasted_without_enter = false;
                                usage::event(
                                    "enter-again",
                                    serde_json::json!({
                                        "session": (this.context.session_id)(cx),
                                        "terminal": this.context.terminal.entity_id().as_u64(),
                                        "why": why,
                                        "row": row,
                                        "after_ms": after_ms,
                                        "quiet_ms": quiet_ms,
                                        "late": gave_up,
                                        "chars": text.chars().count(),
                                    }),
                                );
                            });
                            if written.is_err() {
                                return;
                            }
                            log::debug!(
                                "claude tab {tab:?} box presses Enter once more: {why}, {after_ms} ms after the paste, the screen at rest for {quiet_ms} ms, Claude idle, its input row shows {row}"
                            );
                            entered_again = true;
                        }
                        // With other text before or behind it, a message
                        // without its Enter gets none: the bottom row
                        // says where it is as soon as that screen is at
                        // rest, and not 5 s after the paste.
                        if enter_after_echo
                            && !entered_again
                            && !look.alone
                            && quiet_for >= SCREEN_SETTLE
                        {
                            this.update(cx, |this, cx| {
                                if !std::mem::replace(&mut this.still_in_row, true) {
                                    cx.notify();
                                }
                            })
                            .ok();
                        }
                    }
                    // Nothing told: the next message goes on, and this one
                    // stays where it is. The bottom row says what the
                    // screen shows: nothing at all in that time, or the
                    // message still in Claude's input row, for as long as
                    // it shows there.
                    let waited = now.saturating_duration_since(started);
                    if gave_up || waited >= CONFIRM_GIVES_UP {
                        gave_up = true;
                        // A row that holds other text will never show the
                        // message as the box wrote it: the box stops
                        // looking, the bottom row says "Text waits in
                        // Claude's input", and the next message takes
                        // that text out on its way. On 2026-11-23 Claude
                        // put the owner's message into its row with the
                        // last line first (`paste_pieces`): the box
                        // looked on for as long as the tab lived, said
                        // "Sent, Claude hasn't shown it yet", and every
                        // message after it came back. A part of the
                        // message is one still coming in: 120 lines were
                        // not all there 5 s after they went, at 250 ms
                        // and 80 kbit/s.
                        if look.other_text
                            && look.wakeups != wakeups_before
                            && quiet_for >= OTHER_TEXT_SETTLE
                        {
                            break;
                        }
                        let silent = quiet_for >= CONFIRM_GIVES_UP && !look.in_row;
                        let told = this.update(cx, |this, cx| {
                            this.pasted_unconfirmed = false;
                            if silent && this.sent_unshown.is_none() {
                                this.sent_unshown = Some(false);
                                cx.notify();
                            }
                            if this.still_in_row != look.in_row {
                                this.still_in_row = look.in_row;
                                cx.notify();
                            }
                            (
                                this.still_in_row || this.pasted_unshown,
                                this.sent_unshown.is_some(),
                            )
                        });
                        // A note stays until a sign of the message comes,
                        // which the box goes on looking for, also for as
                        // long as no screen has shown the message at all.
                        match told {
                            Ok((true, _)) => tick = Duration::from_millis(500),
                            Ok((false, true)) if waited < SENT_UNSHOWN_LASTS => {
                                tick = Duration::from_millis(500)
                            }
                            Ok((false, false)) if waited < CONFIRM_GIVES_UP * 2 => {}
                            _ => break,
                        }
                    }
                    cx.background_executor().timer(tick).await;
                }
                this.update(cx, |this, cx| {
                    this.pasted_unconfirmed = false;
                    this.pasted_unshown = false;
                    if this.sent_unshown.take().is_some() | std::mem::take(&mut this.still_in_row) {
                        cx.notify();
                    }
                })
                .ok();
            });
    }

    /// The message pasted last no longer holds the next one back, and the
    /// box no longer looks for a sign of it.
    fn stop_waiting_for_last_paste(&mut self, cx: &mut Context<Self>) {
        log::debug!(
            "claude tab {:?} box stops waiting for a screen that shows its last paste",
            self.context.terminal.entity_id()
        );
        self.confirming = Task::ready(());
        self.pasted_unconfirmed = false;
        self.pasted_unshown = false;
        self.enter_after_echo = true;
        if self.sent_unshown.take().is_some() | std::mem::take(&mut self.still_in_row) {
            cx.notify();
        }
    }

    /// The usage record's line of how the wait behind a paste no screen
    /// showed ended once the box had asked Claude for its screen: what
    /// Claude's input row showed then, or that no screen came, and how
    /// long after the box asked.
    fn unshown_paste_ended(&self, how: &'static str, after: Duration, cx: &App) {
        log::debug!(
            "claude tab {:?} box had asked for Claude's screen {} ms ago: {how}",
            self.context.terminal.entity_id(),
            after.as_millis()
        );
        usage::event(
            "screen-asked",
            serde_json::json!({
                "session": (self.context.session_id)(cx),
                "terminal": self.context.terminal.entity_id().as_u64(),
                "how": how,
                "after_ms": after.as_millis() as u64,
            }),
        );
    }

    /// What the terminal shows where the message pasted last should be,
    /// which no screen has shown as the box wrote it (`pasted_unshown`).
    fn unshown_paste(&self, cx: &App) -> UnshownPaste {
        let Screen::Prompt { input, .. } = self.screen_now(cx) else {
            return UnshownPaste::OtherScreen;
        };
        let input = without_spaces(&input);
        if !input.is_empty() && self.last_pasted.contains(&input) {
            UnshownPaste::Part(input)
        } else {
            UnshownPaste::NotThere
        }
    }

    /// Claude's input row holds the message the box pasted last, as text
    /// or as the images Claude made of it.
    fn row_shows_last_pasted(&self, input: &str) -> bool {
        let input = without_spaces(input);
        !self.last_pasted.is_empty()
            && (row_shows(&input, &self.last_pasted)
                || (self.last_pasted_names_images && shows_only_images(&input))
                || (self.last_pasted_without_enter && input.starts_with(&self.last_pasted)))
    }

    /// The note that Claude's input row still shows the box's message goes
    /// with the first screen that shows the row without it, and not half a
    /// second later, when the box looks next: at 5.1 s it stood for a
    /// message Claude had long taken (a review in a real Zed, 2026-11-23).
    fn still_in_row_now(&mut self, cx: &mut Context<Self>) {
        if !self.still_in_row {
            return;
        }
        if let Screen::Prompt { input, .. } = self.screen_now(cx)
            && !self.row_shows_last_pasted(&input)
        {
            self.still_in_row = false;
            cx.notify();
        }
    }

    /// How many rows of the conversation above Claude's input row show a
    /// message that starts as `sent` does, both without their spaces:
    /// one more than before the paste tells that Claude has the message,
    /// in the conversation or in its queue.
    fn shown_as_message(&self, sent: &str, cx: &App) -> usize {
        let rows = screen_rows(self.context.terminal.read(cx));
        let Screen::Prompt {
            rows: prompt_rows, ..
        } = read_screen(&rows)
        else {
            return 0;
        };
        rows[..rows.len().saturating_sub(prompt_rows)]
            .iter()
            .filter(|row| {
                row.trim_start()
                    .strip_prefix('❯')
                    .map(without_spaces)
                    .is_some_and(|shown| !shown.is_empty() && sent.starts_with(&shown))
            })
            .count()
    }

    /// How many of the messages in the session's transcript, as far as the
    /// sidebar read it, are `text`.
    fn in_transcript(&self, text: &str, cx: &App) -> usize {
        (self.context.session_id)(cx)
            .and_then(|id| {
                self.context
                    .store
                    .read(cx)
                    .sessions()
                    .iter()
                    .find(|session| session.id == id)
                    .map(|session| {
                        session
                            .stats
                            .prompts
                            .iter()
                            .filter(|prompt| prompt.trim() == text)
                            .count()
                    })
            })
            .unwrap_or(0)
    }

    /// Empties the box after a send, also of Copilot's suggestion for the
    /// text that just went, which an emptied buffer would otherwise keep.
    fn clear_box(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.message_editor.update(cx, |editor, cx| {
            editor.clear(window, cx);
            editor.editor().update(cx, |editor, cx| {
                editor.cancel(&editor::actions::Cancel, window, cx);
                editor.skip_cursor_animation();
            });
        });
        self.thumbnails.clear();
    }

    /// Stops a message that waits for Claude and puts it back in the box.
    fn cancel_send(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.sending.take().is_some() {
            self.enter_after_echo = false;
            usage::event(
                "message-back-in-box",
                serde_json::json!({
                    "session": (self.context.session_id)(cx),
                    "terminal": self.context.terminal.entity_id().as_u64(),
                }),
            );
            self.send_note = None;
            self.set_read_only(false, cx);
            self.restore_pending(window, cx);
            // A message stopped while it waited for its image or files, which
            // another window's box of the session sent meanwhile: it went.
            if self.held_keys.is_some() && self.sent_elsewhere(cx) {
                self.drop_sent_message(window, cx);
            }
            self.release_held_keys(window, cx);
            cx.notify();
        }
    }

    /// Empties the box of a message another window's box of the session sent;
    /// keys held meanwhile, released after, are new and save again.
    fn drop_sent_message(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.program_edit = true;
        let editor = self.message_editor.read(cx).editor().clone();
        editor.update(cx, |editor, cx| editor.set_text("", window, cx));
        // A save this box had scheduled would write its older draft over the
        // one the sending box saved.
        if self.held_keys.as_deref().is_none_or(str::is_empty) {
            self.save_draft = Task::ready(());
            self.draft_changed.store(false, Ordering::Relaxed);
        }
    }

    fn release_held_keys(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(held) = self.held_keys.take() else {
            return;
        };
        let editor = self.message_editor.read(cx).editor().clone();
        // After the message that came back, as after an Escape, they start a
        // line of their own.
        let after_message = !self.message_editor.read(cx).is_empty(cx);
        editor.update(cx, |editor, cx| {
            editor.set_expects_character_input(true);
            if !held.is_empty() {
                editor.move_to_end(&editor::actions::MoveToEnd, window, cx);
                if after_message {
                    editor.insert("\n", window, cx);
                }
                editor.insert(&held, window, cx);
            }
        });
    }

    /// Whether text typed into the terminal would go into an input row
    /// hidden under the box: Claude's, or the preview's while it waits for a
    /// message. The screen is read this moment, as a question that just came
    /// gets the keys before the box settled on it. Not once the shell is back
    /// in front, as after Claude was killed, whose last screen stays.
    fn takes_terminal_text(&self, cx: &App) -> bool {
        !self.shell_in_front(cx)
            && (matches!(self.screen_now(cx), Screen::Prompt { .. })
                || self.preview_waits_for_message(cx)
                // Typed in the moment after what Claude shows took the
                // keys: it was meant for the box, see `handed_at`.
                || self.guarded_since(cx).is_some())
    }

    /// While a message waits for its image to land, the editor still holds
    /// it, as the paste lands there, so edits must not reach the editor:
    /// typing, Backspace and Shift+Enter go to the keys held for the next
    /// message, Enter, Escape and pastes do what they do then (see
    /// `paste_held`), other edits are dropped, and commands of the window
    /// and of Zed, such as closing the tab or quitting, go on. Runs before
    /// the keys are dispatched.
    fn held_keystroke(
        &mut self,
        event: &gpui::KeystrokeEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.sending.is_none()
            || self.held_keys.is_none()
            || !self.message_editor.focus_handle(cx).contains_focused(window, cx)
        {
            return;
        }
        // The keys of a chord that started go on, as W after Cmd+K.
        if window.has_pending_keystrokes() {
            return;
        }
        let keystroke = &event.keystroke;
        let (bindings, pending) = cx
            .key_bindings()
            .borrow()
            .bindings_for_input(std::slice::from_ref(keystroke), &event.context_stack);
        // What would change the message: the editor's edits (Copy only reads
        // it), the agent's sends and the history taking its place.
        let edits = bindings.iter().any(|binding| {
            let name = binding.action().name();
            (name.starts_with("editor::") && name != gpui::Action::name(&editor::actions::Copy))
                || name.starts_with("agent::")
                || name == gpui::Action::name(&PreviousMessage)
                || name == gpui::Action::name(&NextMessage)
        });
        // The first key of a chord goes on, as Cmd+K does.
        if pending || (!bindings.is_empty() && !edits) {
            return;
        }
        let modifiers = keystroke.modifiers;
        let paste_modifier = if cfg!(target_os = "macos") {
            modifiers.platform
        } else {
            modifiers.control
        };
        let passes = match keystroke.key.as_str() {
            "escape" | "enter" => !modifiers.modified(),
            "v" => paste_modifier && !modifiers.alt && !modifiers.shift,
            _ => false,
        };
        if passes {
            return;
        }
        cx.stop_propagation();
        self.schedule_draft_save(cx);
        let Some(held) = &mut self.held_keys else {
            return;
        };
        if keystroke.key == "backspace" && !modifiers.modified() {
            held.pop();
        } else if keystroke.key == "enter" && modifiers.shift && !modifiers.control && !modifiers.platform {
            // As an Enter then, none before anything was typed.
            if !held.is_empty() {
                held.push('\n');
            }
        } else if !modifiers.control
            && !modifiers.platform
            && let Some(text) = &keystroke.key_char
            && !text.chars().any(char::is_control)
        {
            held.push_str(text);
        }
    }

    fn hold_menu_edit<A: gpui::Action>(&mut self, _: &A, _: &mut Window, cx: &mut Context<Self>) {
        if self.sending.is_some() && self.held_keys.is_some() {
            cx.stop_propagation();
        }
    }

    /// A paste while a message waits for its image: text goes to the held
    /// keys; an image or file waits for its turn, as the held keys are text.
    fn paste_held(&mut self, cx: &mut Context<Self>) {
        let Some(clipboard) = cx.read_from_clipboard() else {
            return;
        };
        if matches!(
            clipboard.entries().first(),
            Some(ClipboardEntry::Image(_) | ClipboardEntry::ExternalPaths(_))
        ) {
            self.show_toast(IMAGE_STILL_PASTING.into(), cx);
        } else if let (Some(held), Some(text)) = (&mut self.held_keys, clipboard.text()) {
            held.extend(
                text.chars()
                    .filter(|character| !character.is_control() || matches!(character, '\n' | '\t')),
            );
            self.schedule_draft_save(cx);
        }
    }

    /// Text you typed or pasted into the terminal, see `on_text` in
    /// `ClaudeInput::attach`: it goes in at the box's cursor, and the box has
    /// the keys again.
    fn type_from_terminal(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.keys_why = Some(("typed-in-terminal", Instant::now()));
        self.message_editor.focus_handle(cx).focus(window, cx);
        // While a message waits for its image to land, the box takes no
        // text; what you type waits for the next message, as in the box.
        if let Some(held) = &mut self.held_keys {
            held.extend(
                text.chars()
                    .filter(|character| !character.is_control() || matches!(character, '\n' | '\t')),
            );
            self.schedule_draft_save(cx);
            return;
        }
        // As if typed in the box: a message Claude gave back after a stop
        // comes back selected, and what you type takes its place.
        let editor = self.message_editor.read(cx).editor().clone();
        editor.update(cx, |editor, cx| editor.insert(text, window, cx));
    }

    /// Gives the keys back to the box when this tab's terminal has them.
    fn focus_box_from_terminal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let terminal_focused = self
            .context
            .terminal_view
            .upgrade()
            .is_some_and(|view| view.read(cx).terminal_is_focused(window));
        if terminal_focused {
            self.keys_why = Some(("box-took-back", Instant::now()));
            self.message_editor.focus_handle(cx).focus(window, cx);
        }
    }

    /// A message that didn't go comes back into the box, whose bottom row
    /// says why. The usage record gets the reason too: before 2026-11-18 it
    /// noted only a message you took back yourself, and a send that failed,
    /// as for a file over 20 MB on 2026-11-16, left a `send-message` there
    /// with nothing after it.
    fn bring_back(&mut self, why: String, window: &mut Window, cx: &mut Context<Self>) {
        usage::event(
            "message-back-in-box",
            serde_json::json!({
                "session": (self.context.session_id)(cx),
                "terminal": self.context.terminal.entity_id().as_u64(),
                "why": why,
            }),
        );
        self.show_toast(why, cx);
        self.restore_pending(window, cx);
    }

    /// Puts the message that didn't go back before what you typed since.
    fn restore_pending(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((mut blocks, local_files)) = self.pending.take() else {
            return;
        };
        let typed_since = self
            .message_editor
            .read(cx)
            .draft_content_blocks_snapshot(cx);
        let typed = !typed_since.is_empty();
        if typed {
            blocks.push(acp::ContentBlock::Text(acp::TextContent::new("\n")));
            blocks.extend(typed_since);
        }
        self.message_editor
            .update(cx, |editor, cx| editor.set_message(blocks, window, cx));
        // Selected, as a message Claude gives back after a stop is, so that
        // what you type next takes its place instead of going on after it.
        if !typed {
            let editor = self.message_editor.read(cx).editor().clone();
            editor.update(cx, |editor, cx| {
                editor.select_all(&editor::actions::SelectAll, window, cx);
                editor.skip_cursor_animation();
            });
        }
        self.local_files.extend(local_files);
    }

    fn claude_text(
        &mut self,
        blocks: Vec<acp::ContentBlock>,
        local_files: Vec<LocalFile>,
        cx: &mut Context<Self>,
    ) -> Task<Result<String>> {
        let project = self.context.project.read(cx);
        let path_style = project.path_style(cx);
        let root: Option<PathBuf> = project
            .visible_worktrees(cx)
            .next()
            .map(|worktree| worktree.read(cx).abs_path().to_path_buf());
        let client = project.remote_client();
        let needs_upload = blocks.iter().any(|block| match block {
            acp::ContentBlock::Image(image) => !is_file_image(image, path_style),
            _ => false,
        }) || (client.is_some() && !local_files.is_empty());
        if needs_upload {
            self.send_note = Some(Note::plain("Uploading…"));
            cx.notify();
        }
        // A pasted image comes back without its picture when an undo or a
        // cut and paste restores its link; it can't go to Claude, and the
        // message stays in the box rather than going without it.
        let lost_images = blocks
            .iter()
            .map(|block| match block {
                acp::ContentBlock::Text(content) => without_lost_images(&content.text).1,
                acp::ContentBlock::ResourceLink(link) => usize::from(matches!(
                    MentionUri::parse(&link.uri, path_style),
                    Ok(MentionUri::PastedImage { .. })
                )),
                _ => 0,
            })
            .sum::<usize>();
        if lost_images > 0 {
            return Task::ready(Err(anyhow::anyhow!(
                "an image in it lost its picture after an undo or a cut. Paste the image again, or delete it"
            )));
        }
        cx.spawn(async move |_, cx| {
            // The message's parts, and whether each is text of the box's own:
            // only there stands a file of this machine, as text, so a mention
            // of the host's file with the same path stays that file.
            let mut parts: Vec<(String, bool)> = Vec::new();
            let push_mention_part = |parts: &mut Vec<(String, bool)>, mention: &str| {
                let mut part = parts
                    .iter()
                    .rev()
                    .find_map(|(part, _)| part.chars().last())
                    .map(String::from)
                    .unwrap_or_default();
                let before = part.len();
                push_mention(&mut part, mention);
                parts.push((part.split_off(before), false));
            };
            for block in blocks {
                match block {
                    acp::ContentBlock::Text(content) => {
                        parts.push((without_lost_images(&content.text).0, true));
                    }
                    acp::ContentBlock::ResourceLink(link) => {
                        let uri = MentionUri::parse(&link.uri, path_style).ok();
                        let mentioned =
                            uri.and_then(|uri| mention_for_uri(&uri, root.as_deref(), path_style));
                        push_mention_part(&mut parts, &mentioned.unwrap_or(link.name));
                    }
                    acp::ContentBlock::Image(image) => {
                        if let Some(Ok(MentionUri::File { abs_path })) = image
                            .uri
                            .as_deref()
                            .map(|uri| MentionUri::parse(uri, path_style))
                        {
                            let path = session_path(&abs_path, root.as_deref(), path_style);
                            push_mention_part(&mut parts, &mention(&path, None));
                            continue;
                        }
                        let bytes = base64::engine::general_purpose::STANDARD
                            .decode(image.data.as_bytes())
                            .context("reading a pasted image")?;
                        let extension = ImageFormat::from_mime_type(&image.mime_type)
                            .map_or("png", |format| format.extension());
                        let upload = remote_upload::Upload {
                            name: remote_upload::upload_name("image", extension),
                            bytes,
                        };
                        let path = store(upload, client.clone(), cx).await?;
                        let path = if path_style.is_windows() {
                            path.replace('\\', "/")
                        } else {
                            path
                        };
                        push_mention_part(&mut parts, &mention(&path, None));
                    }
                    _ => {}
                }
            }
            if let Some(client) = client {
                let tokens: Vec<String> = local_files.iter().map(|file| file.token.clone()).collect();
                for file in local_files {
                    let mentioned = parts.iter().any(|(part, own)| {
                        *own && whole_mentions(part, &file.token, &tokens).next().is_some()
                    });
                    if !mentioned {
                        continue;
                    }
                    let upload = cx
                        .background_spawn({
                            let path = file.path.clone();
                            async move { remote_upload::read_upload(&path) }
                        })
                        .await?;
                    let path = store(upload, Some(client.clone()), cx).await?;
                    let path = if path_style.is_windows() {
                        path.replace('\\', "/")
                    } else {
                        path
                    };
                    replace_in_own_text(&mut parts, &file.token, &tokens, &mention(&path, None));
                }
            }
            let text: String = parts.into_iter().map(|(part, _)| part).collect();
            Ok(for_claude_input(&text))
        })
    }

    fn show_toast(&mut self, message: String, cx: &mut Context<Self>) {
        log::debug!(
            "claude tab {:?} box says {message:?}",
            self.context.terminal.entity_id()
        );
        usage::event(
            "toast",
            serde_json::json!({
                "text": message,
                "session": (self.context.session_id)(cx),
                "terminal": self.context.terminal.entity_id().as_u64(),
            }),
        );
        self.flash = Some(message.into());
        self.clear_flash = cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_secs(8)).await;
            this.update(cx, |this, cx| {
                this.flash = None;
                cx.notify();
            })
            .ok();
        });
        cx.notify();
    }

    // --- Drafts ----------------------------------------------------------

    fn schedule_draft_save(&mut self, cx: &mut Context<Self>) {
        if !self.restored {
            return;
        }
        self.draft_changed.store(true, Ordering::Relaxed);
        self.save_draft = cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_secs(1)).await;
            this.update(cx, |this, cx| {
                this.save_draft_now(cx).detach_and_log_err(cx)
            })
            .ok();
        });
    }

    /// Writes the draft, and keeps it for a tab of the same session that
    /// opens before the write is done, such as when you open a session again
    /// from its ended tab.
    pub(crate) fn save_draft_now(&self, cx: &mut App) -> Task<Result<()>> {
        match (self.context.session_id)(cx) {
            Some(session_id) => self.save_draft_for(session_id, cx),
            None => Task::ready(Ok(())),
        }
    }

    /// For the sidebar, which knows the session while it is being updated.
    /// Closing the tab or quitting saves the box when its draft changed
    /// since it last saved, and when it holds what you wrote that the saved
    /// draft no longer is, as another window's box of the session saved over
    /// it since. A box that only shows what it got back, or what was saved,
    /// saves nothing: the same session's box in another window may have
    /// saved a newer draft.
    fn saves_on_close(&self, cx: &App) -> bool {
        self.draft_changed.load(Ordering::Relaxed)
            || (self.context.session_id)(cx)
                .is_some_and(|session_id| self.saves_on_close_for(&session_id, cx))
    }

    fn saves_on_close_for(&self, session_id: &str, cx: &App) -> bool {
        if self.draft_changed.load(Ordering::Relaxed) {
            return true;
        }
        let saved = cx
            .try_global::<LatestDrafts>()
            .and_then(|drafts| drafts.0.get(session_id).cloned());
        self.holds_text(cx) && saved.is_none_or(|saved| saved != self.draft_payload(cx))
    }

    /// For the sidebar, as a new tab of session `session_id` takes this
    /// tab's place: saves the draft now, as it would when the tab closes,
    /// since the new tab's box reads the draft before this one is gone.
    pub(crate) fn hand_over_draft(&self, session_id: &str, cx: &mut App) {
        if self.saves_on_close_for(session_id, cx) {
            self.save_draft_for(session_id.to_string(), cx)
                .detach_and_log_err(cx);
        }
    }

    pub(crate) fn save_draft_for(&self, session_id: String, cx: &mut App) -> Task<Result<()>> {
        // Changed again if the write fails, so that closing the tab tries
        // once more.
        self.draft_changed.store(false, Ordering::Relaxed);
        let changed = self.draft_changed.clone();
        let kvp = db::kvp::KeyValueStore::global(cx);
        let payload = self.draft_payload(cx);
        cx.default_global::<LatestDrafts>()
            .0
            .insert(session_id.clone(), payload.clone());
        let Some(payload) = payload else {
            return cx.background_spawn(async move {
                let deleted = kvp.scoped(DRAFTS).delete(session_id).await;
                if deleted.is_err() {
                    changed.store(true, Ordering::Relaxed);
                }
                deleted
            });
        };
        cx.background_spawn(async move {
            let written = kvp.scoped(DRAFTS).write(session_id, payload).await;
            if written.is_err() {
                changed.store(true, Ordering::Relaxed);
            }
            written
        })
    }

    /// The draft as saved, none for an empty box with nothing sent.
    fn draft_payload(&self, cx: &App) -> Option<String> {
        let undelivered = self.undelivered_preview_message();
        let held = self.held_keys.as_deref().filter(|held| !held.is_empty());
        if self.message_editor.read(cx).is_empty(cx)
            && self.local_files.is_empty()
            && self.sent.is_empty()
            && self.pending.is_none()
            && self.queued.is_empty()
            && undelivered.is_none()
            && held.is_none()
        {
            return None;
        }
        // A message that waits for Claude is out of the box; if the tab
        // closes meanwhile, it comes back as the draft.
        let mut blocks = Vec::new();
        let mut local_files = Vec::new();
        if let Some(text) = undelivered {
            blocks.push(acp::ContentBlock::Text(acp::TextContent::new(text)));
        }
        if let Some((pending, pending_files)) = &self.pending {
            if !blocks.is_empty() {
                blocks.push(acp::ContentBlock::Text(acp::TextContent::new("\n")));
            }
            blocks.extend(pending.iter().cloned());
            local_files.extend(pending_files.iter().cloned());
        }
        // The ones behind it come back after it, in their order.
        for message in &self.queued {
            if !blocks.is_empty() {
                blocks.push(acp::ContentBlock::Text(acp::TextContent::new("\n\n")));
            }
            blocks.extend(message.blocks.iter().cloned());
            local_files.extend(message.files.iter().cloned());
        }
        let typed = self
            .message_editor
            .read(cx)
            .draft_content_blocks_snapshot(cx);
        if !blocks.is_empty() && !typed.is_empty() {
            blocks.push(acp::ContentBlock::Text(acp::TextContent::new("\n")));
        }
        blocks.extend(typed);
        // What you typed while the message waited for its image.
        if let Some(held) = held {
            if !blocks.is_empty() {
                blocks.push(acp::ContentBlock::Text(acp::TextContent::new("\n")));
            }
            blocks.push(acp::ContentBlock::Text(acp::TextContent::new(held)));
        }
        local_files.extend(self.local_files.iter().cloned());
        let draft = Draft {
            blocks,
            local_files,
            sent: self.sent[self.sent.len().saturating_sub(MAX_SAVED_SENT)..].to_vec(),
        };
        serde_json::to_string(&draft).log_err()
    }

    fn drop_message_sent_elsewhere(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(session_id) = (self.context.session_id)(cx) else {
            return;
        };
        let Some(SentMessage {
            sender,
            identity: text,
            at: sent_at,
            ..
        }) = cx
            .try_global::<SentMessages>()
            .and_then(|sent| sent.0.get(&session_id)?.last().cloned())
        else {
            return;
        };
        // Once per send: a send in another session changes the global too.
        // One from before this box was made can't have been its draft: the
        // sending box saved the draft without it. A box whose message waits
        // for its image checks once the wait ends (`sent_elsewhere`).
        if sender == cx.entity_id()
            || self.seen_sent_at == Some(sent_at)
            || sent_at < self.created_at
            || self.held_keys.is_some()
        {
            return;
        }
        self.seen_sent_at = Some(sent_at);
        let editor = self.message_editor.read(cx).editor().clone();
        if !self.message_editor.read(cx).is_empty(cx)
            && identity_hash(&self.draft_identity(cx)) == text
        {
            // A save this box had scheduled would write its older draft over
            // the one the sending box saved.
            self.save_draft = Task::ready(());
            self.draft_changed.store(false, Ordering::Relaxed);
            self.program_edit = true;
            editor.update(cx, |editor, cx| editor.set_text("", window, cx));
        } else if self.pending.is_some() && identity_hash(&self.taken_text) == text {
            // This box took the same draft to send too, and it waits, as for
            // Claude to be done: it went from the other box.
            self.pending = None;
            self.taken_text.clear();
            self.cancel_send(window, cx);
            // Nothing of it is left to save, unless you typed since: a save
            // of this box would write its older history over the draft the
            // sending box saved, or delete it.
            if self.message_editor.read(cx).is_empty(cx) {
                self.save_draft = Task::ready(());
                self.draft_changed.store(false, Ordering::Relaxed);
            }
        }
    }

    /// The box holds what another window's box of the session sent while
    /// this one waited for its image or files; a message sent before that,
    /// as the same text an hour ago, is no reason to drop this one.
    fn sent_elsewhere(&self, cx: &Context<Self>) -> bool {
        let Some(session_id) = (self.context.session_id)(cx) else {
            return false;
        };
        let Some(waiting_since) = self.held_since else {
            return false;
        };
        if self.message_editor.read(cx).is_empty(cx) {
            return false;
        }
        let text = identity_hash(&self.message_editor.read(cx).text(cx));
        cx.try_global::<SentMessages>()
            .and_then(|sent| sent.0.get(&session_id))
            .is_some_and(|sends| {
                sends.iter().any(|sent| {
                    sent.sender != cx.entity_id() && sent.at >= waiting_since && sent.text == text
                })
            })
    }

    /// What the box holds, images and mentions included: two pasted images
    /// read the same as text.
    fn draft_identity(&self, cx: &App) -> String {
        let blocks = self
            .message_editor
            .read(cx)
            .draft_content_blocks_snapshot(cx);
        serde_json::to_string(&blocks).unwrap_or_default()
    }

    /// The tab of a session gets back what you left unsent in it. A new
    /// session has no id yet, so it starts empty.
    fn restore_draft(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let draft = (self.context.session_id)(cx).and_then(|session_id| {
            let raw = match cx
                .try_global::<LatestDrafts>()
                .and_then(|drafts| drafts.0.get(&session_id))
            {
                Some(latest) => latest.clone(),
                None => db::kvp::KeyValueStore::global(cx)
                    .scoped(DRAFTS)
                    .read(&session_id)
                    .log_err()
                    .flatten(),
            }?;
            serde_json::from_str::<Draft>(&raw).log_err()
        });
        if let Some(draft) = draft {
            if !draft.blocks.is_empty() {
                self.message_editor.update(cx, |editor, cx| {
                    editor.set_message(draft.blocks, window, cx)
                });
                self.restored_text = Some(self.message_editor.read(cx).text(cx));
            }
            self.local_files = draft.local_files;
            self.removed_files.clear();
            self.sent = draft.sent;
        }
        self.restored = true;
    }

    // --- Rendering -------------------------------------------------------

    /// The mode Claude's footer showed last: while Claude asks something
    /// or shows a list, the footer is gone but the mode stays, and so it
    /// does while a narrow terminal cuts it off the footer.
    fn mode(&self) -> Option<Mode> {
        match &self.screen {
            Screen::Prompt { mode, .. } => mode.or(self.last_mode),
            Screen::Question | Screen::Other => self.last_mode,
        }
    }

    fn transcript_model(&self, cx: &App) -> Option<String> {
        let id = (self.context.session_id)(cx)?;
        self.context
            .store
            .read(cx)
            .sessions()
            .iter()
            .find(|session| session.id == id)?
            .stats
            .model
            .clone()
    }

    fn model_label(&self, cx: &App) -> Option<SharedString> {
        let id = (self.context.session_id)(cx)?;
        let store = self.context.store.read(cx);
        let model = store
            .sessions()
            .iter()
            .find(|session| session.id == id)?
            .stats
            .model
            .clone()?;
        let known = self.models.iter().find(|candidate| {
            candidate.value != "default"
                && candidate
                    .resolved
                    .as_deref()
                    .is_some_and(|resolved| resolved == model || resolved.contains(&model))
        });
        Some(match known {
            Some(known) => known.display_name.clone().into(),
            None => model
                .trim_start_matches("global.")
                .trim_start_matches("us.")
                .trim_start_matches("anthropic.")
                .to_string()
                .into(),
        })
    }

    /// Claude's banner names the model it started with, also a resumed
    /// session's, which the transcript names only with the next answer.
    fn read_banner_model(&mut self, cx: &mut Context<Self>) {
        let rows = self.context.terminal.read(cx).screen_bottom_rows(200);
        let Some(name) = banner_model_name(&rows) else {
            return;
        };
        let transcript_model = self.transcript_model(cx);
        self.picked_model = Some((name.into(), transcript_model));
    }

    /// After the picker, Claude says "Set model to <name>" and the
    /// transcript names the model only with the next answer.
    fn read_picked_model(&mut self, cx: &mut Context<Self>) {
        self.picking_model = false;
        // A short conversation in a tall tab leaves the line far above the
        // input row.
        let rows = self.context.terminal.read(cx).screen_bottom_rows(200);
        // Only Claude's last answer to the picker counts: after an Escape it
        // says "Kept model as …", and an older "Set model to" above (or one
        // the conversation shows) is stale.
        let Some(row) = rows
            .iter()
            .rev()
            .find(|row| row.contains("Set model to ") || row.contains("Kept model as "))
        else {
            return;
        };
        let name = match row.split_once("Kept model as ") {
            Some((_, kept)) => Some(kept.trim().to_string()).filter(|name| !name.is_empty()),
            None => picked_model_name(row),
        };
        let Some(name) = name else {
            return;
        };
        let transcript_model = self.transcript_model(cx);
        self.picked_model = Some((name.into(), transcript_model));
    }

    fn stats<'a>(&self, cx: &'a App) -> Option<&'a SessionStats> {
        let id = (self.context.session_id)(cx)?;
        self.context
            .store
            .read(cx)
            .sessions()
            .iter()
            .find(|session| session.id == id)
            .map(|session| &session.stats)
    }

    /// The model's name as Claude shows it, such as "Opus 5.5 (1M context)".
    fn model_name(&self, cx: &App) -> Option<SharedString> {
        let transcript_model = self.transcript_model(cx);
        self.picked_model
            .as_ref()
            // A session /clear just started names no model yet; Claude keeps
            // the one it ran with.
            .filter(|(_, named_then)| transcript_model.is_none() || *named_then == transcript_model)
            .map(|(picked, _)| picked.clone())
            .or_else(|| self.models_loaded.then(|| self.model_label(cx)).flatten())
            .or_else(|| self.default_model_label())
    }

    /// The tokens in the context when Claude last replied, and the size of
    /// its window.
    /// What the session's agent reports about it through its extension.
    fn reported(&self, cx: &App) -> Option<claude_sessions::Reported> {
        let id = (self.context.session_id)(cx)?;
        self.context.store.read(cx).live(&id)?.reported.clone()
    }

    fn context_usage(&self, cx: &App) -> Option<(u64, u64)> {
        if let Some(reported) = self.reported(cx) {
            return Some((reported.context_tokens?, reported.context_window?));
        }
        let stats = self.stats(cx)?;
        let used = stats.context_tokens?;
        // An end of a transcript without Claude's request in it: the model
        // its replies name tells, and for an older model the "1M" in the
        // name of the one picked.
        let size = stats.context_window.unwrap_or_else(|| {
            let long = self.model_name(cx).is_some_and(|name| name.contains("1M"));
            claude_sessions::context_window(stats.model.as_deref().unwrap_or_default(), long)
        });
        Some((used, size))
    }

    fn render_mode_button(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let mode = self.mode().filter(|_| !self.terminal_ended(cx))?;
        let focus_handle = self.message_editor.focus_handle(cx);
        Some(
            div()
                .debug_selector(|| "claude-input-mode".into())
                .child(
                    // An id per mode: a tooltip that shows stays as it was built,
                    // and would name the mode before your click.
                    Button::new(("claude-input-mode", mode as usize), mode.short_label())
                        .start_icon(
                            Icon::new(mode.icon())
                                .size(IconSize::XSmall)
                                .color(mode.color()),
                        )
                        .label_size(LabelSize::Small)
                        .color(mode.color())
                        .tooltip(move |_, cx| {
                            Tooltip::with_meta_in(
                                mode.title(),
                                Some(&CycleMode),
                                mode.description(),
                                &focus_handle,
                                cx,
                            )
                        })
                        // A click only puts the keys into the box, as a click
                        // anywhere else in it; the mode changes by Shift+Tab.
                        // Until 2026-11-22 a click was Claude's next mode, and
                        // every click in eight days of the usage record was a
                        // slip on the way into the box (the owner's choice,
                        // see the mode tag in DESIGN.md).
                        .style(ButtonStyle::Transparent)
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.used("mode-tag", Via::Pointer, cx);
                            this.message_editor.focus_handle(cx).focus(window, cx);
                        })),
                )
                .into_any_element(),
        )
    }

    fn render_model(&self, cx: &App) -> Option<AnyElement> {
        // An agent that reports its model names it; Claude's shows on its
        // screen.
        let reported = self
            .reported(cx)
            .and_then(|reported| reported.model)
            .map(|model| {
                SharedString::from(model.rsplit('/').next().unwrap_or(&model).to_string())
            });
        if reported.is_none() && !matches!(self.screen, Screen::Prompt { .. }) {
            return None;
        }
        let Some(name) = reported.or_else(|| self.model_name(cx)) else {
            return None;
        };
        // The context's tooltip has the whole name, such as "(1M context)".
        let mut short = name.split(" (").next().unwrap_or(&name).to_string();
        // What Claude's footer, which the box hides, tells of the work it
        // left running.
        if let Screen::Prompt { extras, .. } = &self.screen
            && !extras.is_empty()
        {
            short = format!("{short} · {extras}");
        }
        Some(
            div()
                .min_w_0()
                .overflow_hidden()
                .child(
                    Label::new(short)
                        .size(LabelSize::Small)
                        .color(Color::Muted)
                        .truncate(),
                )
                .into_any_element(),
        )
    }

    fn render_note(&self, note: Note, cx: &mut Context<Self>) -> AnyElement {
        let color = match note.tone {
            Tone::Muted => Color::Muted,
            Tone::Warning => Color::Warning,
            Tone::Error => Color::Error,
        };
        let icon = match (note.tone, note.action) {
            (Tone::Muted, _) => None,
            (_, Some(NoteAction::Answer)) => Some(IconName::CircleHelp),
            _ => Some(IconName::Warning),
        };
        h_flex()
            // A note of its own for each text, so a tooltip that shows
            // doesn't stay with the note before.
            .id(SharedString::from(format!(
                "claude-input-note-{}",
                note.text
            )))
            .min_w_0()
            .gap_1()
            .children(icon.map(|icon| Icon::new(icon).size(IconSize::XSmall).color(color)))
            .child(
                div().min_w_0().overflow_hidden().child(
                    Label::new(note.text.clone())
                        .size(LabelSize::Small)
                        .color(color)
                        .truncate(),
                ),
            )
            .when_some(note.detail.clone(), |this, detail| {
                this.tooltip(Tooltip::text(detail))
            })
            .children(
                note.action
                    .map(|action| self.render_note_action(action, cx)),
            )
            .into_any_element()
    }

    fn render_note_action(&self, action: NoteAction, cx: &mut Context<Self>) -> AnyElement {
        let label = match action {
            NoteAction::Answer => "Answer",
            NoteAction::UseTerminal => "Use it",
            NoteAction::ShowInput => "Show",
            NoteAction::Back => "Back",
            NoteAction::Reopen => "Reopen",
        };
        let focus_handle = self.message_editor.focus_handle(cx);
        let button = Button::new("claude-input-note-action", label)
            .style(ButtonStyle::Filled)
            .label_size(LabelSize::Small);
        match action {
            // Opening the session again updates this box, as the new tab
            // takes its text, so it can't run while the box is updated.
            NoteAction::Reopen => {
                let reopen = self.context.reopen.clone();
                button
                    .start_icon(
                        Icon::new(IconName::RotateCcw)
                            .size(IconSize::XSmall)
                            .color(Color::Muted),
                    )
                    .on_click(move |_, window, cx| {
                        usage::action(
                            "note-button",
                            Via::Pointer,
                            serde_json::json!({"button": label}),
                        );
                        reopen(window, cx)
                    })
            }
            _ => button
                .key_binding(
                    KeyBinding::for_action_in(&ToggleInputFocus, &focus_handle, cx)
                        .size(rems_from_px(11_f32)),
                )
                .on_click(move |_, window, cx| {
                    usage::action(
                        "note-button",
                        Via::Pointer,
                        serde_json::json!({"button": label}),
                    );
                    if action == NoteAction::Back {
                        // A click in the box put the keys there already.
                        focus_handle.focus(window, cx);
                    } else {
                        // As Ctrl+G, which also shows Claude's input row.
                        window.dispatch_action(Box::new(ToggleInputFocus), cx);
                    }
                }),
        }
        .into_any_element()
    }

    /// How full the context is, with what else the transcript tells on hover.
    fn render_context(&self, used: u64, size: u64, cx: &mut Context<Self>) -> AnyElement {
        let percent = context_percent(used, size);
        let (color, label_color) = if percent >= 90 {
            (cx.theme().status().error, Color::Error)
        } else if percent >= 75 {
            (cx.theme().status().warning, Color::Warning)
        } else {
            (cx.theme().colors().text_muted, Color::Muted)
        };
        let title = self.model_name(cx);
        let stats = self.stats(cx);
        let turns = stats.map_or(0, |stats| stats.turns);
        let last_turn = stats.and_then(|stats| stats.last_turn);
        h_flex()
            .id("claude-input-context")
            .flex_none()
            .gap_1()
            .px_1()
            .child(
                CircularProgress::new(used as f32, size as f32, px(14.), cx)
                    .stroke_width(px(2.))
                    .progress_color(color),
            )
            .child(
                Label::new(format!("{percent}%"))
                    .size(LabelSize::XSmall)
                    .color(label_color),
            )
            .tooltip(Tooltip::element(move |_, _| {
                let row = |name: &str, value: String| {
                    h_flex()
                        .gap_3()
                        .child(
                            div()
                                .w_16()
                                .child(Label::new(name.to_string()).color(Color::Muted)),
                        )
                        .child(Label::new(value))
                };
                v_flex()
                    .gap_1()
                    .children(title.clone().map(Label::new))
                    .child(row(
                        "Context",
                        format!(
                            "{} of {} ({percent}%)",
                            short_count(used),
                            short_count(size)
                        ),
                    ))
                    // Only a whole transcript tells, not the end of one on
                    // an SSH host.
                    .when(turns > 0, |this| {
                        this.child(row("Turns", turns.to_string()))
                    })
                    .when_some(last_turn, |this, turn| {
                        this.child(row("Last turn", last_turn_text(turn)))
                    })
                    .child(
                        Label::new("/compact frees space. /model switches the model.")
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    )
                    .into_any_element()
            }))
            .into_any_element()
    }

    /// Sends /compact, which only goes while Claude waits for a message.
    fn render_compact(&self, used: u64, size: u64, cx: &mut Context<Self>) -> Option<AnyElement> {
        let idle = matches!(self.screen, Screen::Prompt { .. })
            && !self.working(cx)
            && self.sending.is_none()
            && self.claude_input().is_empty();
        (context_percent(used, size) >= 90 && idle).then(|| {
            Button::new("claude-input-compact", "Compact")
                .style(ButtonStyle::Filled)
                .label_size(LabelSize::Small)
                .tooltip(Tooltip::text(
                    "Send /compact: Claude sums up the conversation to free its context",
                ))
                .on_click(cx.listener(|this, _, window, cx| {
                    this.used("compact", Via::Pointer, cx);
                    if this.claude_ready(cx) && !this.working(cx) && this.sending.is_none() {
                        this.command_at_enter = true;
                        this.submit("/compact".to_string(), window, cx);
                    }
                }))
                .into_any_element()
        })
    }

    /// The model a session uses before its transcript names one: the one
    /// Claude's default stands for.
    fn default_model_label(&self) -> Option<SharedString> {
        let default = self.models.iter().find(|model| model.value == "default")?;
        let resolved = default.resolved.as_deref()?;
        self.models
            .iter()
            .find(|model| model.value != "default" && model.resolved.as_deref() == Some(resolved))
            .map(|model| model.display_name.clone().into())
    }

    /// The messages that wait, above the text: the one on its way once it
    /// waits for something, and the ones behind it. A click puts one back
    /// into the box to edit, see [`Self::edit_waiting`].
    fn render_waiting(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        const ROWS_SHOWN: usize = 3;
        let head = self
            .pending
            .as_ref()
            .filter(|_| {
                self.sending.is_some() && (self.send_note.is_some() || !self.queued.is_empty())
            })
            .map(|(blocks, files)| (self.taken_plain.as_str(), attachments(blocks, files)));
        if head.is_none() && self.queued.is_empty() && self.editing_queued.is_none() {
            return None;
        }
        let can_edit = self.editing_queued.is_none();
        let hover = cx.theme().colors().ghost_element_hover;
        let row = |id: ElementId, text: &str, files: usize, place: Option<usize>, cx: &mut Context<Self>| {
            let line = text
                .lines()
                .map(str::trim)
                .find(|line| !line.is_empty())
                .unwrap_or("")
                .to_string();
            h_flex()
                .id(id)
                .w_full()
                .min_w_0()
                .gap_1()
                .px_1()
                .rounded_sm()
                .child(
                    Icon::new(if place.is_none() {
                        IconName::CountdownTimer
                    } else {
                        IconName::Clock
                    })
                    .size(IconSize::XSmall)
                    .color(Color::Muted),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(Label::new(line).size(LabelSize::Small).color(Color::Muted).truncate()),
                )
                .when(files > 0, |row| {
                    row.child(
                        Label::new(if files == 1 {
                            "1 file".to_string()
                        } else {
                            format!("{files} files")
                        })
                        .size(LabelSize::XSmall)
                        .color(Color::Muted),
                    )
                })
                .when(can_edit, |row| {
                    row.cursor_pointer()
                        .hover(move |style| style.bg(hover))
                        .tooltip(Tooltip::text("Edit this message; it keeps its place"))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.edit_waiting(place, window, cx)
                        }))
                })
                .into_any_element()
        };
        let editing_row = || {
            h_flex()
                .w_full()
                .gap_1()
                .px_1()
                .child(Icon::new(IconName::Pencil).size(IconSize::XSmall).color(Color::Muted))
                .child(
                    Label::new("Editing in the box; Enter puts it back in its place")
                        .size(LabelSize::Small)
                        .color(Color::Muted)
                        .italic(),
                )
                .into_any_element()
        };
        let mut rows: Vec<AnyElement> = Vec::new();
        if let Some((text, files)) = head {
            rows.push(row("claude-input-waiting-head".into(), text, files, None, cx));
        }
        for (place, message) in self.queued.iter().enumerate() {
            if self.editing_queued == Some(place) {
                rows.push(editing_row());
            }
            rows.push(row(
                ("claude-input-waiting", place).into(),
                &message.plain,
                attachments(&message.blocks, &message.files),
                Some(place),
                cx,
            ));
        }
        if self
            .editing_queued
            .is_some_and(|place| place >= self.queued.len())
        {
            rows.push(editing_row());
        }
        let more = rows.len().saturating_sub(ROWS_SHOWN);
        rows.truncate(ROWS_SHOWN);
        Some(
            v_flex()
                .id("claude-input-waiting-list")
                .w_full()
                .gap_0p5()
                .pb_1()
                .children(rows)
                .when(more > 0, |list| {
                    list.child(
                        Label::new(format!("+{more} more"))
                            .size(LabelSize::XSmall)
                            .color(Color::Muted),
                    )
                })
                .into_any_element(),
        )
    }

    fn render_button(&self, cx: &mut Context<Self>) -> AnyElement {
        let empty = self.message_editor.read(cx).is_empty(cx);
        if self.sending.is_some() || (!self.queued.is_empty() && empty) {
            // The note above the text says what the message waits for.
            // Filled like the Send button it takes the place of, so the
            // button keeps its shape from Send to this to Stop.
            return IconButton::new("claude-input-cancel-send", IconName::Close)
                .style(ButtonStyle::Filled)
                .tooltip(Tooltip::text(if self.queued.is_empty() {
                    "Keep the message in the box"
                } else {
                    "Keep the waiting messages in the box"
                }))
                .on_click(cx.listener(|this, _, window, cx| {
                    this.used("keep-message", Via::Pointer, cx);
                    this.take_back_waiting(window, cx);
                }))
                .into_any_element();
        }
        let ended = self.terminal_ended(cx);
        // What the screen said before the terminal ended no longer holds.
        let working = self.working(cx) && !ended;
        if working && empty {
            return IconButton::new("claude-input-stop", IconName::Stop)
                .icon_color(Color::Error)
                .style(ButtonStyle::Tinted(ui::TintColor::Error))
                .tooltip(Tooltip::text("Stop Claude (Esc)"))
                .on_click(cx.listener(|this, _, _, cx| {
                    this.used("stop-claude", Via::Pointer, cx);
                    this.stop_claude(cx)
                }))
                .into_any_element();
        }
        let icon = if working {
            IconName::QueueMessage
        } else {
            IconName::Send
        };
        let disabled = empty || ended;
        let focus_handle = self.message_editor.focus_handle(cx);
        IconButton::new("claude-input-send", icon)
            .style(ButtonStyle::Filled)
            .icon_color(if disabled {
                Color::Muted
            } else {
                Color::Accent
            })
            .disabled(disabled)
            // With the keys as they are bound, like the mode button's.
            .tooltip(move |window, cx| {
                if working {
                    let immediately =
                        ui::text_for_action(&agent_ui::SendImmediately, window, cx)
                            .map(|keys| format!("Send Immediately: {keys}"))
                            .unwrap_or_default();
                    Tooltip::with_meta_in(
                        "Queue and Send",
                        Some(&zed_actions::agent::Chat),
                        immediately,
                        &focus_handle,
                        cx,
                    )
                } else {
                    Tooltip::for_action_in("Send", &zed_actions::agent::Chat, &focus_handle, cx)
                }
            })
            .on_click(cx.listener(|this, _, window, cx| {
                this.used("send-message", Via::Pointer, cx);
                this.send(false, window, cx)
            }))
            .into_any_element()
    }

    fn render_thumbnails(&mut self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let images = self.message_editor.read(cx).images(cx);
        // An image of a message Enter already took lands in the box a moment
        // before the box empties; its thumbnail would grow the box for that.
        if images.is_empty() || self.held_keys.is_some() {
            self.thumbnails.clear();
            return None;
        }
        self.thumbnails
            .retain(|crease_id, _| images.iter().any(|(id, ..)| id == crease_id));
        let mut row = h_flex().gap_1p5().pb_1();
        for (ix, (crease_id, name, image)) in images.into_iter().enumerate() {
            let thumbnail = match self.thumbnails.get(&crease_id) {
                Some(thumbnail) => thumbnail.clone(),
                None => {
                    let Some(bytes) = base64::engine::general_purpose::STANDARD
                        .decode(image.data.as_bytes())
                        .log_err()
                    else {
                        continue;
                    };
                    let thumbnail = Arc::new(Image::from_bytes(image.format, bytes));
                    self.thumbnails.insert(crease_id, thumbnail.clone());
                    thumbnail
                }
            };
            let group = SharedString::from(format!("claude-input-thumbnail-{ix}"));
            row = row.child(
                div()
                    .id(("claude-input-thumbnail", ix))
                    .group(group.clone())
                    .relative()
                    .size(px(56.))
                    .rounded_md()
                    .overflow_hidden()
                    .border_1()
                    .border_color(cx.theme().colors().border)
                    .tooltip(Tooltip::text(name))
                    .child(
                        img(thumbnail)
                            .size_full()
                            .object_fit(gpui::ObjectFit::Cover),
                    )
                    .child(
                        div()
                            .absolute()
                            .top_0p5()
                            .right_0p5()
                            .visible_on_hover(group)
                            .child(
                                IconButton::new(("claude-input-remove-image", ix), IconName::Close)
                                    .icon_size(IconSize::XSmall)
                                    .style(ButtonStyle::Filled)
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.used("remove-image", Via::Pointer, cx);
                                        this.message_editor.update(cx, |editor, cx| {
                                            editor.remove_mention(crease_id, window, cx)
                                        });
                                    })),
                            ),
                    ),
            );
        }
        Some(row.into_any_element())
    }

    fn note(&self, window: &Window, cx: &App) -> Option<Note> {
        if (self.terminal_waits || self.respawn_silent) && self.send_note.is_none() {
            let host = self.context.host.as_deref().unwrap_or("the host");
            return Some(Note {
                text: format!("Reconnecting to {host}…").into(),
                detail: Some(
                    format!(
                        "The connection to {host} dropped. Claude shows here again once Zed is connected; a message you send waits until then."
                    )
                    .into(),
                ),
                tone: Tone::Warning,
                action: None,
            });
        }
        if self.terminal_ended(cx) {
            let has_text = !self.message_editor.read(cx).is_empty(cx) || self.pending.is_some();
            let has_session = (self.context.session_id)(cx).is_some();
            let detail = match (has_session, has_text) {
                (true, true) => {
                    "This terminal has ended. Open the session again from the sidebar; your text goes with it."
                }
                (true, false) => {
                    "This terminal has ended. Open the session again from the sidebar."
                }
                (false, _) => "This terminal has ended.",
            };
            return Some(Note {
                text: "Terminal ended".into(),
                detail: Some(detail.into()),
                tone: Tone::Error,
                action: has_session.then_some(NoteAction::Reopen),
            });
        }
        if let Some(flash) = &self.flash {
            return Some(Note {
                text: flash.clone(),
                detail: Some(flash.clone()),
                tone: Tone::Warning,
                action: None,
            });
        }
        if let Some(note) = &self.send_note {
            return Some(note.clone());
        }
        // Once the tab's connection was made anew, the message may not
        // have arrived: a paste into a connection Zed then gave up on was
        // gone with it (all packets lost for 48 s from before the Enter,
        // on a test instance, 2026-11-22). After 8 s without packets the
        // message arrived 15 s after the Enter, and the terminal drew 6 s
        // before that: output alone doesn't tell.
        if self.still_in_row {
            return Some(Note::plain("Your message is still in Claude's input row").detail(
                "Claude's input row still shows the message 5 seconds after it went: Claude kept it there, or its screen is behind. The next message you send waits until the row shows without it. Ctrl+G shows the row: Enter there sends the message, Ctrl+U clears a row of it.",
            ));
        }
        if let Some(dropped) = self.sent_unshown {
            return Some(if dropped {
                Note::plain("Claude hasn't shown your message").detail(
                    "The connection dropped after your message went, and Claude's screen doesn't show it: it may not have arrived. Up brings it back.",
                )
            } else {
                Note::plain("Sent, Claude hasn't shown it yet").detail(
                    "Your message went to Claude 5 seconds ago, and its screen shows no sign of it yet: the connection may have stalled. Wait for it before you type the message again.",
                )
            });
        }
        if (self.prompt_shown || self.context.preview) && self.back_at_shell(&self.screen, cx) {
            return Some(
                Note::plain("Claude ended")
                    .detail("Claude Code ended in this tab, which shows its shell now. Open the session again from the sidebar.")
                    .action(NoteAction::Reopen),
            );
        }
        if self.context.preview {
            return None;
        }
        if self.watches(cx) {
            return Some(Note::plain("Shown in another tab or Mac").detail(
                "Another Zed tab shows this session, in this window, another window or on another Mac, and this tab watches it. Enter in the terminal, a message or a click on its row shows it here.",
            ));
        }
        let terminal_focused = self
            .context
            .terminal_view
            .upgrade()
            .is_some_and(|view| view.read(cx).terminal_is_focused(window));
        // The shell of a tab of this machine is in front before the script
        // typed into it runs, too.
        let script_ended = self.shell_in_front(cx) && self.preview_script_seen.get();
        Some(match (&self.screen, terminal_focused) {
            // Text the box couldn't take out of Claude's input row
            // (`take_claude_input`) waits there, out of view while the
            // terminal doesn't have the focus.
            // Not the box's own message on its way: over a lagging
            // connection its echo stands there for seconds (the note
            // showed 3 to 4.5 s after a send at 60 ms and 300 kbit/s),
            // and at 250 ms and 80 kbit/s a message of 120 lines was
            // still coming into the row 5 s after it went.
            (Screen::Prompt { input, .. }, false)
                if !input.is_empty()
                    && !self.pasted_unconfirmed
                    && !self.pasted_unshown
                    && self
                        .submitted_at
                        .is_none_or(|submitted| submitted.elapsed() > Duration::from_secs(3)) =>
            {
                Note::plain("Text waits in Claude's input")
                    .detail("Claude's input row holds text the box didn't put there. Ctrl+G shows it. A message you send goes alone: the text goes into the history first, where Up brings it back.")
                    .action(NoteAction::ShowInput)
            }
            (Screen::Prompt { .. }, _) => return None,
            // The script of a tab opened for a session that didn't run
            // starts Claude before anything of it shows, which takes as
            // long as Claude Code takes to start: after a click on a
            // stopped session of an SSH host the tab and its box were
            // there and the row's spinner had stopped, and the terminal
            // stayed empty for 0.6 to 10 s (7 opens on the MacBook up to
            // 2026-11-15) with nothing telling that Claude was on its
            // way. Until Claude's input row shows; a question takes the
            // note's place, an ended terminal says so above, and a tab of
            // this machine whose script ended is a shell again.
            (Screen::Other, _) if self.starting && !script_ended => {
                Note::plain("Starting Claude…").detail(
                    "Claude Code is starting this session, which didn't run. It shows here once it has started; a message you send waits until then.",
                )
            }
            (Screen::Other, _) if !self.prompt_seen => return None,
            (Screen::Question, true) => Note::plain("Answering in the terminal")
                .detail("Answer in the terminal above. You'll be back here when Claude's prompt returns.")
                .action(NoteAction::Back),
            (Screen::Question, false) if !self.prompt_seen => {
                Note::asking("Claude asks before it starts")
                    .detail("Claude asks something before it starts. Press Ctrl+G to answer; your message waits.")
            }
            // Panels such as /help end with a list's hint too.
            (Screen::Question, false) => Note::asking("Claude is asking above").detail(
                "Claude asks something or shows a list above. Ctrl+G to answer, Escape to close it.",
            ),
            // Claude's own hint there names only Ctrl+O, letters typed
            // into the view are dropped, and "v" opens it in vi inside
            // the tab: until 2026-11-21 the bottom row said "Typing in the
            // terminal" (the review of that day).
            (Screen::Other, true)
                if ClaudeView::Transcript
                    .shows(&screen_rows(self.context.terminal.read(cx))) =>
            {
                Note::plain("Claude's transcript: Escape closes it")
                    .detail("Claude shows its transcript, which has the keys: the arrows scroll, and Escape, Ctrl+O or q close it. You'll be back here when Claude's prompt returns.")
                    .action(NoteAction::Back)
            }
            (Screen::Other, true) => Note::plain("Typing in the terminal")
                .detail("The terminal has the keys. Ctrl+G comes back here.")
                .action(NoteAction::Back),
            // What you type there starts a new session.
            (Screen::Other, false) if self.session_list => Note::plain("Claude lists its sessions")
                .detail("Claude shows its list of sessions in this tab; what you type there starts a new session. Enter goes back to the session, Ctrl+G uses the list.")
                .action(NoteAction::UseTerminal),
            // A terminal that shows nothing yet, as a tab that attaches to
            // a session before `claude attach` drew (a tab that attaches
            // counts as one where Claude ran, `prompt_seen`): the note
            // showed for the 0.1 to 0.3 s the terminal was empty, with
            // every tab opened for a running session (2026-11-18).
            (Screen::Other, false)
                if screen_rows(self.context.terminal.read(cx))
                    .iter()
                    .all(|row| row.trim().is_empty()) =>
            {
                return None;
            }
            (Screen::Other, false) => Note::plain("Claude shows something above")
                .detail("Claude shows something above. Ctrl+G to use it, Escape to close it.")
                .action(NoteAction::UseTerminal),
        })
    }

    fn key_context(&self, cx: &App) -> KeyContext {
        let mut context = KeyContext::new_with_defaults();
        context.add("ClaudeInputBox");
        let showing_history = self
            .history
            .as_ref()
            .is_some_and(|(_, shown)| *shown == self.message_editor.read(cx).text(cx));
        let empty = self.message_editor.read(cx).is_empty(cx);
        if showing_history || empty {
            context.add("history");
        }
        if empty {
            context.add("empty");
        }
        // Claude moves the command it runs to the background on Ctrl+B
        // also with text in its input row, which stays (Claude Code
        // 2.1.330); with nothing to move, the key moves the cursor.
        if self.offers_background && self.working(cx) {
            context.add("background");
        }
        context
    }
}

fn is_file_image(image: &acp::ImageContent, path_style: PathStyle) -> bool {
    matches!(
        image
            .uri
            .as_deref()
            .map(|uri| MentionUri::parse(uri, path_style)),
        Some(Ok(MentionUri::File { .. }))
    )
}

fn mention_for_uri(uri: &MentionUri, root: Option<&Path>, path_style: PathStyle) -> Option<String> {
    match uri {
        MentionUri::File { abs_path } | MentionUri::Directory { abs_path } => {
            Some(mention(&session_path(abs_path, root, path_style), None))
        }
        MentionUri::Symbol {
            abs_path,
            line_range,
            ..
        } => Some(mention(
            &session_path(abs_path, root, path_style),
            Some(line_range.clone()),
        )),
        MentionUri::Selection {
            abs_path: Some(abs_path),
            line_range,
            ..
        } => Some(mention(
            &session_path(abs_path, root, path_style),
            Some(line_range.clone()),
        )),
        _ => None,
    }
}

/// Whether the file starts as an image the Agent Panel's editor reads does:
/// PNG, JPEG, GIF, WebP, BMP or TIFF.
fn reads_as_image(path: &Path) -> bool {
    use std::io::Read as _;
    // A FIFO or a device named like an image would block the read.
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    // A file only in iCloud would be downloaded first, with Zed waiting; it
    // goes as a file, which is read when the message is sent.
    #[cfg(target_os = "macos")]
    {
        use std::os::macos::fs::MetadataExt as _;
        const SF_DATALESS: u32 = 0x4000_0000;
        if metadata.st_flags() & SF_DATALESS != 0 {
            return false;
        }
    }
    let mut head = [0u8; 12];
    let Ok(read) = std::fs::File::open(path).and_then(|mut file| file.read(&mut head)) else {
        return false;
    };
    // The signatures `image::guess_format` takes, which the editor uses.
    let head = &head[..read];
    head.starts_with(b"\x89PNG\r\n\x1a\n")
        || head.starts_with(b"\xFF\xD8\xFF")
        || head.starts_with(b"GIF87a")
        || head.starts_with(b"GIF89a")
        || (head.starts_with(b"RIFF") && head.get(8..12) == Some(&b"WEBP"[..]))
        || head.starts_with(b"BM")
        || head.starts_with(b"II*\0")
        || head.starts_with(b"MM\0*")
}

/// Image files the Agent Panel's editor shows as images.
fn is_image_path(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            ["png", "jpg", "jpeg", "gif", "webp", "bmp", "tif", "tiff"]
                .iter()
                .any(|known| known.eq_ignore_ascii_case(extension))
        })
}

/// Stores a file where Claude reads it: on the SSH host through `client`,
/// or else in this machine's temporary folder. Returns its path there.
/// Where images and files sent to a session on this machine go. Tests keep
/// them in their own data folder, out of the machine's temp folder.
fn local_upload_dir() -> PathBuf {
    if cfg!(test) {
        paths::data_dir().join("zed-uploads")
    } else {
        std::env::temp_dir().join("zed-uploads")
    }
}

async fn store(
    upload: remote_upload::Upload,
    client: Option<Entity<remote::RemoteClient>>,
    cx: &mut gpui::AsyncApp,
) -> Result<String> {
    if let Some(client) = client {
        return remote_upload::store(&client, upload, cx).await;
    }
    cx.background_spawn(async move {
        let dir = local_upload_dir();
        std::fs::create_dir_all(&dir)?;
        // Like the folder on SSH hosts, files go after a day.
        if let Ok(entries) = std::fs::read_dir(&dir) {
            for entry in entries.flatten() {
                let old = entry
                    .metadata()
                    .and_then(|metadata| metadata.modified())
                    .ok()
                    .and_then(|modified| modified.elapsed().ok())
                    .is_some_and(|age| age > Duration::from_secs(24 * 60 * 60));
                if old {
                    std::fs::remove_file(entry.path()).log_err();
                }
            }
        }
        let path = dir.join(&upload.name);
        std::fs::write(&path, &upload.bytes)?;
        anyhow::Ok(path.to_string_lossy().into_owned())
    })
    .await
}

fn file_placeholder(name: SharedString, path: PathBuf) -> FoldPlaceholder {
    FoldPlaceholder {
        render: Arc::new(move |fold_id, _range, _cx| {
            ui::ButtonLike::new(fold_id)
                .style(ButtonStyle::Outlined)
                .size(ui::ButtonSize::Compact)
                .tooltip(Tooltip::text(path.to_string_lossy().into_owned()))
                .child(
                    h_flex()
                        .gap_1()
                        .child(
                            Icon::new(IconName::File)
                                .size(IconSize::XSmall)
                                .color(Color::Muted),
                        )
                        .child(Label::new(name.clone()).size(LabelSize::Small)),
                )
                .into_any_element()
        }),
        merge_adjacent: false,
        ..Default::default()
    }
}

impl Focusable for ClaudeInput {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.message_editor.focus_handle(cx)
    }
}

impl Render for ClaudeInput {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // While a connection prompt of the project in front, as of Zed's
        // connection dialog or Remote Projects, asks for a password or
        // connects on after one, the box takes no text: the prompt takes the
        // focus back when something moves it here, but an input method gets
        // the keys before Zed sees them, in the moment between. The box is
        // drawn only while its project is in front.
        let dialog_holds_keys = remote_connection::prompt_holding_keys(window, cx).is_some();
        if dialog_holds_keys != self.input_held_by_dialog {
            self.input_held_by_dialog = dialog_holds_keys;
            let editor = self.message_editor.read(cx).editor().clone();
            window.defer(cx, move |_, cx| {
                editor.update(cx, |editor, _| editor.set_input_enabled(!dialog_holds_keys))
            });
        }
        let line_height = box_line_height(cx);
        let lines = self.box_lines(cx);
        let focused = self
            .message_editor
            .focus_handle(cx)
            .contains_focused(window, cx);
        let thumbnails = self.render_thumbnails(cx);
        let waiting = self.render_waiting(cx);
        let mode_button = self.render_mode_button(cx);
        // A note takes the model's place, so the row keeps its height when
        // one comes or goes.
        let middle = match self.note(window, cx) {
            Some(note) => Some(self.render_note(note, cx)),
            None => self.render_model(cx),
        };
        let plugin_note = match &self.screen {
            Screen::Prompt { plugin_note, .. } if !plugin_note.is_empty() => {
                Some(plugin_note.clone())
            }
            _ => None,
        };
        let usage = (!self.context.preview && !self.terminal_ended(cx))
            .then(|| self.context_usage(cx))
            .flatten();
        // A terminal of a few columns has no room for the context's ring
        // and button next to the mode and the send button.
        let narrow = self
            .context
            .terminal
            .read(cx)
            .last_content()
            .terminal_bounds
            .num_columns()
            < NARROW_COLUMNS;
        let usage = usage.filter(|_| !narrow);
        let context = usage.map(|(used, size)| self.render_context(used, size, cx));
        let compact = usage.and_then(|(used, size)| self.render_compact(used, size, cx));
        let button = self.render_button(cx);
        // A box that opens with a draft of several lines gets its height for
        // one line from that; one with images too, from the first frame, as
        // the terminal would get a row more when they go with the message.
        // All that shows above the text is measured as one and stays out of
        // that height: the waiting messages were once left in it, and the
        // terminal lost a row, which makes Claude draw everything again,
        // each time a message waited (found on 2026-11-18).
        if let Some((height, measured_lines, above_text)) = self.measured_height.get() {
            self.rest_height = Some(
                height - above_text - line_height * measured_lines.saturating_sub(1) as f32,
            );
        }
        // The box grows over the terminal, which keeps its size; where its
        // bottom rows must show, the terminal shows them above the box.
        let overlay = self.rest_height;
        let raised_rows = self.rows_to_raise(lines, window, cx);
        if let Some(view) = self.context.terminal_view.upgrade()
            && view.read(cx).raised_rows() != raised_rows
        {
            cx.defer_in(window, move |_, _, cx| {
                view.update(cx, |view, cx| view.set_raised_rows(raised_rows, cx))
            });
        }
        let colors = cx.theme().colors();
        let measured_height = self.measured_height.clone();
        let above_text_height = Rc::new(Cell::new(px(0.)));
        let measured_above_text = above_text_height.clone();
        let box_id = cx.entity_id();
        let terminal_line_height = self
            .context
            .terminal
            .read(cx)
            .last_content()
            .terminal_bounds
            .line_height;
        let terminal_background = colors.terminal_background;

        let body = div()
            .key_context(self.key_context(cx))
            // Also a click on the text, which the editor keeps for itself.
            .capture_any_mouse_down(
                cx.listener(|this, _, window, cx| this.claim_size_for_you(window, cx)),
            )
            // A click anywhere in the box, also around its text, puts the
            // keys there; in a split pane they'd go to the other tab's box.
            .on_mouse_down(
                gpui::MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    let focus_handle = this.message_editor.focus_handle(cx);
                    if !focus_handle.contains_focused(window, cx) {
                        focus_handle.focus(window, cx);
                    }
                }),
            )
            .on_action(cx.listener(|this, action: &CycleMode, window, cx| {
                this.used("cycle-mode", Via::Key, cx);
                this.cycle_mode(action, window, cx)
            }))
            .on_action(cx.listener(|this, action: &CopyClaudeScreen, window, cx| {
                this.used("copy-claude-screen", Via::Key, cx);
                this.copy_claude_screen(action, window, cx)
            }))
            .on_action(cx.listener(|this, _: &SendQueuedNow, _, cx| {
                this.used("send-queued-now", Via::Key, cx);
                if this.claude_takes_key("send-queued-now", None, cx) {
                    this.write(b"\x18\x13", cx)
                }
            }))
            .on_action(cx.listener(Self::interrupt))
            .on_action(cx.listener(Self::search_history))
            .on_action(cx.listener(|this, _: &ShowTranscript, _, cx| {
                this.key_for_claude("ctrl-o", Some(ClaudeView::Transcript), cx)
            }))
            .on_action(cx.listener(|this, _: &ToggleTasks, _, cx| {
                this.key_for_claude("ctrl-t", None, cx)
            }))
            .on_action(cx.listener(|this, _: &RedrawScreen, _, cx| {
                this.key_for_claude("ctrl-l", None, cx)
            }))
            .on_action(cx.listener(|this, _: &StopBackgroundAgents, _, cx| {
                this.key_for_claude("ctrl-x ctrl-k", None, cx)
            }))
            .on_action(cx.listener(|this, _: &PickModel, _, cx| {
                this.key_for_claude("alt-p", Some(ClaudeView::ModelPicker), cx)
            }))
            .on_action(cx.listener(|this, _: &ToggleThinking, _, cx| {
                this.key_for_claude("alt-t", None, cx)
            }))
            .on_action(cx.listener(|this, _: &ToggleFastMode, _, cx| {
                this.key_for_claude("alt-o", None, cx)
            }))
            .on_action(cx.listener(|this, _: &RunInBackground, _, cx| {
                if !this.message_editor.read(cx).is_empty(cx)
                    && !(this.offers_background && this.working(cx))
                {
                    cx.propagate();
                    return;
                }
                this.used("run-in-background", Via::Key, cx);
                if !this.claude_takes_key("run-in-background", None, cx) {
                    return;
                }
                this.write(b"\x02", cx);
                // A background session, shown with `claude attach`, runs
                // the command in the background only on a second Ctrl+B,
                // whatever its hint says. Keys that come at once would read
                // as a paste. A plain Claude takes the one.
                let background = (this.context.session_id)(cx).is_some_and(|id| {
                    this.context
                        .store
                        .read(cx)
                        .live(&id)
                        .is_some_and(|live| {
                            live.background
                                && !live.plain
                                && live.agent.shares_session_terminal()
                        })
                });
                if background {
                    let terminal = this.context.terminal.downgrade();
                    cx.spawn(async move |_, cx| {
                        cx.background_executor()
                            .timer(Duration::from_millis(150))
                            .await;
                        terminal
                            .update(cx, |terminal, _| terminal.input(b"\x02".as_slice()))
                            .ok();
                    })
                    .detach();
                }
            }))
            .on_action(cx.listener(|this, action: &PreviousMessage, window, cx| {
                this.used("previous-message", Via::Key, cx);
                this.previous_message(action, window, cx)
            }))
            .on_action(cx.listener(|this, action: &NextMessage, window, cx| {
                this.used("next-message", Via::Key, cx);
                this.next_message(action, window, cx)
            }))
            .capture_action(cx.listener(Self::paste))
            .capture_action(cx.listener(Self::copy_terminal_selection))
            // A message the box took back while Claude works is selected,
            // and Escape would only drop the selection; this Escape stops
            // Claude, as it would with the message gone.
            .capture_action(cx.listener(|this, _: &editor::actions::Cancel, _, cx| {
                let text = this.message_editor.read(cx).text(cx);
                if this.sending.is_none() && this.kept_text.as_deref() == Some(text.as_str()) {
                    if this.working(cx) {
                        this.used("escape", Via::Key, cx);
                        this.kept_text = None;
                        this.stop_claude(cx);
                        cx.stop_propagation();
                    } else if !matches!(this.screen, Screen::Prompt { .. }) {
                        // Closes a panel such as /help, or cancels a question.
                        this.used("escape", Via::Key, cx);
                        this.kept_text = None;
                        this.closed_at = Some(cx.background_executor().now());
                        this.write(b"\x1b", cx);
                        cx.stop_propagation();
                    }
                }
            }))
            // You picked a command in the menu, see `sends_typed_command`.
            .capture_action(cx.listener(
                |this, action: &editor::actions::ConfirmCompletion, window, cx| {
                    if action.item_ix.is_some() {
                        return;
                    }
                    let editor = this.message_editor.read(cx).editor().clone();
                    if !this.sends_typed_command(cx) && !this.sends_typed_slash_word(cx) {
                        return;
                    }
                    editor.update(cx, |editor, cx| {
                        editor.dismiss_menus_and_popups(false, window, cx);
                    });
                    // Behind a message on its way it waits its turn.
                    this.used("send-picked-command", Via::Key, cx);
                    this.send(false, window, cx);
                    // Last: an action dispatched while sending lets the
                    // Enter go on, to the editor's next binding, a new line.
                    cx.stop_propagation();
                },
            ))
            .capture_action(cx.listener(|this, _: &editor::actions::ContextMenuNext, _, _| {
                this.menu_picked = true;
            }))
            .capture_action(cx.listener(
                |this, _: &editor::actions::ContextMenuPrevious, _, _| this.menu_picked = true,
            ))
            .capture_action(cx.listener(|this, _: &editor::actions::ContextMenuFirst, _, _| {
                this.menu_picked = true;
            }))
            .capture_action(cx.listener(|this, _: &editor::actions::ContextMenuLast, _, _| {
                this.menu_picked = true;
            }))
            // Tab in an empty box would put invisible spaces in it. Actions
            // go on in the capture phase unless stopped.
            .capture_action(cx.listener(|this, _: &editor::actions::Tab, _, cx| {
                if this.message_editor.read(cx).is_empty(cx) {
                    this.no_effect("tab", "the box is empty", cx);
                    cx.stop_propagation();
                }
            }))
            // Ctrl+U while an input method composes, see `composing`.
            .capture_action(cx.listener(
                |this, _: &editor::actions::DeleteToBeginningOfLine, _, cx| {
                    if this.composing(cx) {
                        this.no_effect("delete-to-line-start", "the input method is composing", cx);
                        cx.stop_propagation();
                    }
                },
            ))
            // The Edit menu's Undo, Redo and Cut come without a key, which
            // `held_keystroke` would see.
            .capture_action(cx.listener(Self::hold_menu_edit::<editor::actions::Undo>))
            .capture_action(cx.listener(Self::hold_menu_edit::<editor::actions::Redo>))
            .capture_action(cx.listener(Self::hold_menu_edit::<editor::actions::Cut>))
            .capture_key_down(cx.listener(|this, _: &KeyDownEvent, window, cx| {
                // You type here, as after coming back to this Mac, whose
                // window stayed active with the focus in the box.
                this.claim_size_for_you(window, cx);
                if this.sending.is_none() {
                    this.held_keys = None;
                }
            }))
            .relative()
            .w_full()
            .p_2()
            .bg(colors.editor_background)
            .child(
                v_flex()
                    .w_full()
                    .px_2()
                    .py_1()
                    .rounded_md()
                    .border_1()
                    .border_color(if focused {
                        colors.border_focused
                    } else {
                        colors.border
                    })
                    .child(
                        // What shows above the text goes in here, where its
                        // height is measured, see `rest_height`.
                        v_flex()
                            .relative()
                            .w_full()
                            .children(waiting)
                            .children(thumbnails)
                            .child(
                                canvas(
                                    move |bounds, _, _| above_text_height.set(bounds.size.height),
                                    |_, _, _, _| {},
                                )
                                .absolute()
                                .top_0()
                                .left_0()
                                .size_full(),
                            ),
                    )
                    .child(
                        // The editor fills its parent's height.
                        v_flex()
                            .w_full()
                            .h(line_height * lines as f32)
                            .child(self.message_editor.clone()),
                    )
                    .child(
                        h_flex()
                            .w_full()
                            .gap_1()
                            .pt_1()
                            .children(mode_button.map(|button| {
                                div().min_w_0().overflow_hidden().child(button)
                            }))
                            .child(
                                h_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .px_1()
                                    .overflow_hidden()
                                    .children(middle),
                            )
                            .children(plugin_note.map(|note| {
                                div()
                                    .id("claude-input-plugin-note")
                                    .flex_none()
                                    .child(
                                        Icon::new(IconName::Warning)
                                            .size(IconSize::Small)
                                            .color(Color::Warning),
                                    )
                                    .tooltip(Tooltip::text(note))
                            }))
                            .children(context)
                            .children(compact)
                            .child(div().flex_none().child(button)),
                    ),
            )
            .child(
                canvas(
                    move |bounds, window, cx| {
                        let measured = Some((bounds.size.height, lines, measured_above_text.get()));
                        // Drawn again with what was measured: the rows the
                        // terminal moves up by follow from it, and nothing
                        // else may draw the box again while a message waits.
                        if measured_height.replace(measured) != measured {
                            window.defer(cx, move |_, cx| cx.notify(box_id));
                        }
                    },
                    // A box taller than its place covers the terminal by its
                    // own lines, which aren't the terminal's, so the row
                    // right above it would show only in part; that part is
                    // covered too.
                    move |bounds, _, window, _| {
                        let Some(rest_height) = overlay else {
                            return;
                        };
                        let grown = bounds.size.height - rest_height;
                        if grown <= px(0.) || terminal_line_height <= px(0.) {
                            return;
                        }
                        let cut =
                            terminal_line_height * (grown / terminal_line_height).ceil() - grown;
                        if cut > px(0.5) {
                            window.paint_quad(gpui::fill(
                                gpui::Bounds::new(
                                    gpui::point(bounds.origin.x, bounds.origin.y - cut),
                                    gpui::size(bounds.size.width, cut),
                                ),
                                terminal_background,
                            ));
                        }
                    },
                )
                .absolute()
                .top_0()
                .left_0()
                .size_full(),
            );
        match overlay {
            Some(rest_height) => div()
                .relative()
                .w_full()
                .h(rest_height)
                .child(
                    body.absolute()
                        .left_0()
                        .right_0()
                        .bottom_0()
                        // Not while something is dragged, so the pane's drop
                        // target shows over the box too and takes the drop,
                        // as over the terminal.
                        .when(!cx.has_active_drag(), |body| body.occlude()),
                )
                .into_any_element(),
            None => body.into_any_element(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows(text: &str) -> Vec<String> {
        text.lines().map(str::to_string).collect()
    }

    const RULE: &str = "────────────────────────────────────────────────────────";

    #[test]
    fn conversation_for_copilot() {
        let stats =
            |prompts: &[&str], reply: Option<&str>, prompts_after_reply: usize| SessionStats {
                prompts: prompts
                    .iter()
                    .map(|prompt| prompt.to_string())
                    .collect::<Vec<_>>()
                    .into(),
                last_reply: reply.map(Into::into),
                prompts_after_reply,
                ..SessionStats::default()
            };
        assert_eq!(
            copilot_hidden_text(&stats(&[], None, 0)),
            HiddenText {
                before: "import claude\n\n# The message I am sending to Claude, exactly as I type it.\nmessage = \"\"\"".into(),
                after: "\n\"\"\"\n\nclaude.send(message)\n".into(),
            }
        );
        assert_eq!(
            copilot_hidden_text(&stats(&["fix it", "go on"], Some("Done. Tests?"), 0)),
            HiddenText {
                before: concat!(
                    "import claude\n\n# My last messages to Claude and its last reply.\nhistory = [\n",
                    "    (\"me\", \"\"\"fix it\"\"\"),\n",
                    "    (\"me\", \"\"\"go on\"\"\"),\n",
                    "    (\"claude\", \"\"\"Done. Tests?\"\"\"),\n",
                    "]\n\n# The message I am sending to Claude now, exactly as I type it.\nmessage = \"\"\"",
                )
                .into(),
                after: "\n\"\"\"\n\nclaude.send(history, message)\n".into(),
            }
        );
        // A message Claude hasn't answered yet comes after its last text,
        // and quotes in a message don't end its string.
        let hidden = copilot_hidden_text(&stats(&["fix it", "say \"\"\""], Some("Done."), 1));
        assert!(hidden.before.contains(concat!(
            "    (\"me\", \"\"\"fix it\"\"\"),\n",
            "    (\"claude\", \"\"\"Done.\"\"\"),\n",
            "    (\"me\", \"\"\"say \\\"\\\"\\\"\"\"\"),\n]",
        )));

        // The last 10 messages, and Claude's text before them when it is
        // older.
        let prompts: Vec<String> = (1..=12).map(|n| format!("message {n}")).collect();
        let prompts: Vec<&str> = prompts.iter().map(String::as_str).collect();
        let hidden = copilot_hidden_text(&stats(&prompts, Some("Old answer."), 12));
        assert!(hidden.before.contains(
            "history = [\n    (\"claude\", \"\"\"Old answer.\"\"\"),\n    (\"me\", \"\"\"message 3\"\"\"),\n"
        ));
        assert!(!hidden.before.contains("message 2\""));
        assert!(
            hidden
                .before
                .contains("    (\"me\", \"\"\"message 12\"\"\"),\n]")
        );

        let long = format!("{}{}{}", "a".repeat(600), "b".repeat(300), "c".repeat(600));
        let cut = without_middle(&long, 1000);
        assert_eq!(cut, format!("{}\n…\n{}", "a".repeat(500), "c".repeat(500)));
        assert_eq!(without_middle("short", 1000), "short");
    }

    #[test]
    fn finds_claude_input_row() {
        let screen = rows(&format!(
            "● The README describes the alpha project.\n\n{RULE}\n❯ \n{RULE}\n  ⏵⏵ bypass permissions on (shift+tab to cycle) · ← for agents\n"
        ));
        assert_eq!(
            read_screen(&screen),
            Screen::Prompt {
                rows: 4,
                mode: Some(Mode::BypassPermissions),
                working: false,
                footer_whole: true,
                waits_for_agents: false,
                plugin_note: String::new(),
                extras: String::new(),
                input: String::new(),
                list_rows: 0,
                blank_above: 1,
            }
        );
    }

    #[test]
    fn the_footer_tells_this_session_s_own_background_work() {
        let footer = |row: &str| vec![format!("  {row}")];
        assert_eq!(
            footer_extras(&footer(
                "⏵⏵ bypass permissions on · ← 11 agents · PR #189 · 1 shell · ↓ to manage"
            )),
            "PR #189 · 1 shell"
        );
        assert_eq!(
            footer_extras(&footer("⏵⏵ bypass permissions on (shift+tab to cycle) · ← 11 agents")),
            ""
        );
        assert_eq!(
            footer_extras(&footer("⏵⏵ bypass permissions on · 2 shells · esc to interrupt · ctrl+t to hide tasks…")),
            "2 shells"
        );
        let screen = rows(&format!(
            "● Waiting on CI.\n\n{RULE}\n❯ \n{RULE}\n  ⏵⏵ bypass permissions on · ← 11 agents · 1 shell · ↓ to manage\n"
        ));
        let Screen::Prompt { extras, .. } = read_screen(&screen) else {
            panic!("no input row");
        };
        assert_eq!(extras, "1 shell");
    }

    #[test]
    fn reads_work_and_modes_from_the_footer() {
        let working = rows(&format!(
            "✻ Flowing… (12s · thinking)\n{RULE} readme documentation ─\n❯ \n{RULE}\n  ⏵⏵ bypass permissions on · esc to interrupt · 1 shell · ↓ to manage\n"
        ));
        let Screen::Prompt {
            working,
            mode,
            plugin_note,
            ..
        } = read_screen(&working)
        else {
            panic!("no input row");
        };
        assert!(working);
        assert_eq!(mode, Some(Mode::BypassPermissions));
        assert_eq!(plugin_note, "");

        let manual = rows(&format!(
            "{RULE}\n❯ \n{RULE}\n  ⏸ manual mode on · ? for shortcuts · ← for agents\n"
        ));
        assert!(matches!(
            read_screen(&manual),
            Screen::Prompt {
                mode: Some(Mode::Manual),
                ..
            }
        ));
        let plan = rows(&format!(
            "{RULE}\n❯ \n{RULE}\n  ⏸ plan mode on (shift+tab to cycle)\n"
        ));
        assert!(matches!(
            read_screen(&plan),
            Screen::Prompt {
                mode: Some(Mode::Plan),
                ..
            }
        ));
        let shell = rows(&format!("{RULE}\n! ls\n{RULE}\n  ! for shell mode\n"));
        assert!(matches!(
            read_screen(&shell),
            Screen::Prompt { mode: None, .. }
        ));
        // While Claude checks a pasted image's path, the input row stays
        // hidden.
        let pasting = rows(&format!("{RULE}\n❯ what is this @/tmp/a.png\n{RULE}\n  Pasting…\n"));
        let Screen::Prompt { input, .. } = read_screen(&pasting) else {
            panic!("no input row");
        };
        assert_eq!(input, "what is this @/tmp/a.png");
    }

    #[test]
    fn a_spinner_above_tells_work_in_a_narrow_tab() {
        // Claude Code 2.1.301 in 57 columns, a tip and a queued message
        // between its spinner and its input row.
        let screen = rows(&format!(
            "· Enchanting… (4s · ↓ 123 tokens · thought for 1s)\n  ⎿  Tip: Use Plan Mode to prepare\n❯ after that, say QUEUED\n  ctrl+x ctrl+s to send now\n{RULE}\n❯\n{RULE}\n  ⏵⏵ bypass permissions on (shift+tab to cycle) · esc …\n"
        ));
        assert!(matches!(
            read_screen(&screen),
            Screen::Prompt {
                working: true,
                rows: 4,
                ..
            }
        ));
        let done = rows(&format!(
            "✻ Worked for 4s · done 4:02 PM\n{RULE}\n❯\n{RULE}\n  ⏵⏵ bypass permissions on (shift+tab to cycle) · ← fo…\n"
        ));
        assert!(
            matches!(read_screen(&done), Screen::Prompt { working: false, ref plugin_note, .. } if plugin_note.is_empty())
        );
        // Compacting in 44 columns, where the footer has no room for "esc".
        let compacting = rows(&format!(
            "✻ Compacting conversation… (2s)\n{RULE}\n❯\n{RULE}\n  ⏵⏵ bypass permissions on (shift+tab to\n"
        ));
        assert!(matches!(
            read_screen(&compacting),
            Screen::Prompt { working: true, .. }
        ));
        let answer = rows(&format!(
            "· It reads the file, then waits for the next step…\n{RULE}\n❯\n{RULE}\n  ⏵⏵ bypass permissions on (shift+tab to\n"
        ));
        assert!(matches!(
            read_screen(&answer),
            Screen::Prompt { working: false, .. }
        ));
    }

    #[test]
    fn reads_a_footer_with_a_status_line_and_plugin_rows() {
        // Claude Code 2.1.301 on the devbox in 57 columns, with a status line
        // under the footer, a plugin's note above it and a plugin's box
        // between the spinner and the input row.
        let idle = rows(&format!(
            "                                      ◉ xhigh · /effort\n{RULE}\n❯\n{RULE}\n  ⏵⏵ bypass permissions on (shift+tab to cycle) · ← 9 …\n    opus-5-5[1m] · master · 0 turns\n"
        ));
        let Screen::Prompt {
            working,
            mode,
            plugin_note,
            rows: block,
            ..
        } = read_screen(&idle)
        else {
            panic!("no input row");
        };
        assert!(!working);
        assert_eq!(mode, Some(Mode::BypassPermissions));
        // A status line of its own shows in the box no more.
        assert_eq!(plugin_note, "");
        assert_eq!(block, 5);

        let starting = rows(&format!(
            "✽ Sautéing…\n\n{RULE}\n❯\n{RULE}\n  ⚠ bedrock-tools: Language coach: checking…\n  ⏵⏵ bypass permissions on (shift+tab to cycle) · esc …\n    opus-5-5[1m] · master · 0 turns\n"
        ));
        assert!(matches!(
            read_screen(&starting),
            Screen::Prompt {
                working: true,
                mode: Some(Mode::BypassPermissions),
                rows: 6,
                ..
            }
        ));

        let boxed = rows(&format!(
            "✽ Herding… (2s · ↓ 25 tokens)\n╭──────────────────────────────────────────────────╮ [-]\n│ IMPROVED                             [ dismiss ] │\n│ Run `sleep 6`, then reply only: DONE.            │\n╰──────────────────────────────────────────────────╯\n\n{RULE}\n❯\n{RULE}\n  ⏵⏵ bypass permissions on (shift+tab to cycle) · esc …\n    opus-5-5[1m] · master · 0 turns\n"
        ));
        assert!(matches!(
            read_screen(&boxed),
            Screen::Prompt {
                working: true,
                rows: 5,
                ..
            }
        ));
    }

    #[test]
    fn questions_and_lists_hide_the_input_row() {
        // AskUserQuestion, as Claude Code 2.1.301 draws it.
        let question = rows(&format!(
            "Which color do you like?\n❯ 1. red\n  2. blue\n  3. Type something.\n{RULE}\n  4. Chat about this\nEnter to select · ↑/↓ to navigate · Esc to cancel\n"
        ));
        assert_eq!(read_screen(&question), Screen::Question);
        // The fullscreen renderer draws the folder trust check at the top of
        // a tall screen.
        let trust = rows(&format!(
            "Quick safety check: Is this a project you created or one you trust?\n\n❯ 1. Yes, I trust this folder\n  2. No, exit\n\nEnter to confirm · Esc to cancel\n{}.\n",
            "\n".repeat(30)
        ));
        assert_eq!(read_screen(&trust), Screen::Question);
        let model_list = rows(
            "  4. Opus 5.5 (1M context)  Custom Opus model\n❯ 5. Haiku 4.5 ✔  Custom Haiku model\n  ○ Effort not supported for Haiku 4.5\n  Enter to set as default · s to use this session only · Esc to cancel\n",
        );
        assert_eq!(read_screen(&model_list), Screen::Question);
        // The folder trust check a new session in a new folder starts with.
        let trust = rows(
            "Claude Code'll be able to read, edit, and\nexecute files here.\n\nSecurity guide\n\n❯ No, exit\n  Yes, I trust this folder\n\nEnter to confirm · Esc to cancel\n",
        );
        assert_eq!(read_screen(&trust), Screen::Question);
        assert_eq!(read_screen(&rows("Starting…\n\n\n")), Screen::Other);
        assert_eq!(read_screen(&[]), Screen::Other);
    }

    /// A screen of Claude Code 2.1.309 as captured on the devbox in 120
    /// columns and 40 rows, the same with both renderers: the given rows,
    /// "─" for a rule across the screen, the others empty.
    fn screen_2_1_309(given: &[(usize, &str)]) -> Vec<String> {
        let mut screen = vec![String::new(); 40];
        for &(ix, row) in given {
            screen[ix] = if row == "─" {
                "─".repeat(120)
            } else {
                row.to_string()
            };
        }
        screen
    }

    const BANNER_2_1_309: [(usize, &str); 3] = [
        (1, " ▐▛███▛█   Claude Code v2.1.309"),
        (2, "▝▜██████▀  Opus 5.5 · API Usage Billing"),
        (3, " ▝▝   ▝▝   /tmp/fork4-work-991231b1"),
    ];

    #[test]
    fn the_words_of_a_reply_are_no_question() {
        let reply = [
            (
                6,
                "❯ say only Press Esc to cancel or Enter to confirm when you are ready.",
            ),
            (
                9,
                "● Press Esc to cancel or Enter to confirm when you are ready",
            ),
            (11, "✻ Sautéed for 0s · done 9:29 AM"),
        ];
        // Ctrl+O's transcript view has no input row; the hint's words are in
        // the conversation, above its rule.
        let transcript = screen_2_1_309(
            &[
                &BANNER_2_1_309[..],
                &reply,
                &[
                    (38, "─"),
                    (
                        39,
                        "  Showing detailed transcript · ctrl+o to toggle · ↑↓ scroll · v to open in vi · ? for shortcuts                verbose",
                    ),
                ],
            ]
            .concat(),
        );
        assert_eq!(read_screen(&transcript), Screen::Other);
        // A message of yours that starts like an option, there too.
        let numbered = screen_2_1_309(&[
            (6, "❯ 1. first fix the build"),
            (38, "─"),
            (39, "  Showing detailed transcript · ctrl+o to toggle"),
        ]);
        assert_eq!(read_screen(&numbered), Screen::Other);
        // With Claude's input row the reply leaves it as it is.
        let idle = screen_2_1_309(
            &[
                &BANNER_2_1_309[..],
                &reply,
                &[
                    (
                        35,
                        "                                                                                                    ◐ medium · /effort",
                    ),
                    (36, "─"),
                    (37, "❯"),
                    (38, "─"),
                    (
                        39,
                        "  ⏵⏵ bypass permissions on (shift+tab to cycle) · ← for agents",
                    ),
                ],
            ]
            .concat(),
        );
        assert!(matches!(
            read_screen(&idle),
            Screen::Prompt { working: false, .. }
        ));
    }

    #[test]
    fn claudes_lists_of_2_1_309_are_questions() {
        let ask = screen_2_1_309(&[
            (25, "❯ Please pick red or blue"),
            (26, "─"),
            (27, " ☐ Color"),
            (29, "Which color do you like?"),
            (31, "❯ 1. red"),
            (32, "     The color red"),
            (33, "  2. blue"),
            (34, "     The color blue"),
            (35, "  3. Type something."),
            (36, "─"),
            (37, "  4. Chat about this"),
            (39, "Enter to select · ↑/↓ to navigate · Esc to cancel"),
        ]);
        assert_eq!(read_screen(&ask), Screen::Question);
        let trust = screen_2_1_309(&[
            (1, "─"),
            (2, " Accessing workspace:"),
            (4, " /tmp/fork4-trust-991231b1"),
            (
                6,
                " Quick safety check: Is this a project you created or one you trust? (Like your own code, a well-known open source",
            ),
            (
                9,
                " Claude Code'll be able to read, edit, and execute files here.",
            ),
            (11, " Security guide"),
            (13, " ❯ No, exit"),
            (14, "   Yes, I trust this folder"),
            (16, " Enter to confirm · Esc to cancel"),
        ]);
        assert_eq!(read_screen(&trust), Screen::Question);
        // /model, /status and /help have a border of `▔`, which is no rule.
        let border = "▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔ ◐ medium · /effort ▔";
        let model = screen_2_1_309(&[
            (1, "✻ Sautéed for 0s · done 9:29 AM"),
            (23, "✻ Cogitated for 1s · done 9:30 AM"),
            (24, border),
            (25, "   Select model"),
            (
                29,
                "   ❯ 1. Default (recommended) ✔  Use the default model (currently Opus 5.5) · $4/$20 per Mtok",
            ),
            (
                33,
                "     4. Sonnet                   Sonnet 5.5 · Efficient for routine tasks · $2/$10 per Mtok",
            ),
            (37, "   ◐ Medium effort (default) ←/→ to adjust"),
            (
                39,
                "   Enter to set as default · s to use this session only · Esc to cancel",
            ),
        ]);
        assert_eq!(read_screen(&model), Screen::Question);
        let status = screen_2_1_309(&[
            (0, " ▝▝   ▝▝   /tmp/fork4-work-991231b1"),
            (2, border),
            (3, "   Settings  Status   Config   Usage   Stats"),
            (5, "   Version:                    2.1.309"),
            (25, "   Esc to cancel"),
        ]);
        assert_eq!(read_screen(&status), Screen::Question);
        let help = screen_2_1_309(
            &[
                &BANNER_2_1_309[..],
                &[
                    (23, border),
                    (24, "   Help  General   Commands   Custom commands"),
                    (
                        29,
                        "   ! for shell mode          double tap esc to clear input        ctrl + shift + _ to undo",
                    ),
                    (37, "   For more help: https://code.claude.com/docs/en/overview"),
                    (39, "   Esc to cancel"),
                ],
            ]
            .concat(),
        );
        assert_eq!(read_screen(&help), Screen::Question);
    }

    /// What Claude Code draws in a session that has a name. The first screen
    /// is the tester's `out/question-ask-s1-capture.json` of 2026-11-18
    /// (2.1.322, 66 columns), the others are 2.1.327 in 70 columns and 40
    /// rows, in a terminal outside Zed on 2026-11-19.
    #[test]
    fn questions_of_a_session_with_a_name_end_with_its_rule() {
        let ask_2_1_322 = rows(
            "❯ Think for 3 seconds then pick red or blue 0\n\
             ──────────────────────────────────────────────────────────────────\n \u{2610} Color\n\nWhich color do you like?\n\n\
             ❯ 1. red\n     The color red\n  2. blue\n     The color blue\n  3. Type something.\n\
             ──────────────────────────────────────────────────────────────────\n  4. Chat about this\n\n\
             Enter to select · ↑/↓ to navigate · Esc to cancel\n\
             ──────────────────────────────────────── 24 word lowercase label ─\n",
        );
        assert_eq!(read_screen(&ask_2_1_322), Screen::Question);
        let ask_2_1_327 = rows(
            "❯ Think for 1 seconds then pick red or blue 1\n\
             ──────────────────────────────────────────────────────────────────────\n \u{2610} Color\n\nWhich color do you like?\n\n\
             ❯ 1. red\n     The color red\n  2. blue\n     The color blue\n  3. Type something.\n\
             ──────────────────────────────────────────────────────────────────────\n  4. Chat about this\n\n\
             Enter to select · ↑/↓ to navigate · Esc to cancel\n\
             ──────────────────────────────────────────────────── probe name here ─\n\n",
        );
        assert_eq!(read_screen(&ask_2_1_327), Screen::Question);
        let permission = rows(
            "❯ Run the shell command: ping -c 2 127.0.0.1. Then say only P0\n\n\
             \x20 Running the test command\n  ⎿  $ ping -c 2 127.0.0.1\n\n\
             ──────────────────────────────────────────────────────────────────────\n Bash command\n\
             \x20Tip: auto mode handles these prompts for you — choose \"switch to\n\
             \x20auto mode\" below\n Run the test command\n\
             ╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌\n ping -c 2 127.0.0.1\n╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌\n\
             \x20This command requires approval\n\n Do you want to proceed?\n\
             \x20❯ 1. Yes\n   2. Yes, and don’t ask again for: ping *\n\
             \x20  3. Yes, and switch to auto mode · auto mode handles these prompts\n\
             \x20     for you\n   4. No\n\n\
             \x20Esc to cancel · Tab to amend\n\
             ──────────────────────────────────────────────────── probe name here ─\n",
        );
        assert_eq!(read_screen(&permission), Screen::Question);
        // The input row has the name in the rule above it.
        let idle = rows(
            "● OK\n\n──────────────────────────────────────────────────── probe name here ─\n❯ \n──────────────────────────────────────────────────────────────────────\n  ⏸ manual mode on · ? for shortcuts\n",
        );
        assert!(matches!(read_screen(&idle), Screen::Prompt { .. }));
        // The transcript view of Ctrl+O ends with its own hint; a reply
        // above its rule can quote a list's.
        let transcript = rows(
            "● The list says:\n  Esc to cancel · Tab to amend\n\n\
             ──────────────────────────────────────────────────────────────────────\n  Showing detailed transcript · ctrl+o to toggle · ? for shor…verbose\n",
        );
        assert_eq!(read_screen(&transcript), Screen::Other);
        // A rule that ends the screen ends no question by itself.
        let ruled = rows("● The list says:\n  Esc to cancel\n──────────────────────────────────────────────────────────────────────\n● Done\n──────────────────────────────────────────────────── probe name here ─\n");
        assert_eq!(read_screen(&ruled), Screen::Other);
    }

    /// The hints under the panels of Claude Code 2.1.327 (70 columns, in a
    /// terminal outside Zed on 2026-11-19), which say "Esc to close" and
    /// "Esc to go back" where 2.1.322 said "Esc to cancel".
    #[test]
    fn panels_of_2_1_327_are_questions() {
        let help = rows(
            "▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔\n  Help  General   Commands   Custom commands\n\n\
             \x20 For more help: https://code.claude.com/docs/en/overview\n\n\
             \x20 ←/→ to switch · Esc to close\n",
        );
        assert_eq!(read_screen(&help), Screen::Question);
        // The hint folded over two rows.
        let resume = rows(
            "▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔\n  Resume session\n    proj\n\n  No sessions in this project yet\n\n\
             \x20 Ctrl+A to show all projects · Ctrl+B to only show current branch ·\n\
             \x20 Esc to close\n",
        );
        assert_eq!(read_screen(&resume), Screen::Question);
        let permissions = rows(
            "▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔\n  Permissions  Recently blocked   Allow   Ask   Deny   Auto mode\n\n\
             \x20 ❯ Add a new rule…\n\n\
             \x20 ↓ to navigate · ←/→ to switch · / to search · Esc to close\n",
        );
        assert_eq!(read_screen(&permissions), Screen::Question);
        let config = rows(
            "▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔\n    Theme                             Dark mode ›\n    ↓ 13 more\n\n\
             \x20 ↓ to navigate · ↑ to switch tabs · Esc to go back\n",
        );
        assert_eq!(read_screen(&config), Screen::Question);
        // "Esc" ends a row here; "Enter to save" tells.
        let model = rows(
            "▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔\n  Select model\n\n    4. Sonnet                 Sonnet 5.5\n\n\
             \x20 ◐ Medium effort (default)\n\n\
             \x20 ←/→ to adjust · s to use this session only · Enter to save · Esc\n\
             \x20 to cancel\n",
        );
        assert_eq!(read_screen(&model), Screen::Question);
        // A sentence that names the keys is no hint: the note under a tab
        // that watches, and Claude's footer.
        assert!(!is_list_hint(
            "Shown in another tab or on another Mac. Press Enter to show it here."
        ));
        assert!(!is_list_hint("  ⏵⏵ bypass permissions on · esc to interrupt"));
    }

    /// A hint folded where the part that tells starts: /resume of Claude
    /// Code 2.1.327 with its last rows as drawn in a terminal of 65, 47 and
    /// 48 columns outside Zed on 2026-11-19, and of 2.1.322 at 70 columns
    /// (`old-panel-resume.txt` of the day before). Each read as something
    /// else: a message sent from the box then came back after 10 s.
    #[test]
    fn a_hint_folded_in_a_narrow_tab_is_a_question() {
        let panel = |hint: &str| {
            rows(&format!(
                "▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔▔\n  Resume session (1 of 15)\n    proj\n\n\
                 \x20 ❯ (session)\n    13 seconds ago · master · 1.3KB\n    ↓ 7 more\n\n{hint}"
            ))
        };
        // "·" starts the last row.
        let at_65 = panel(
            "  Ctrl+A to show all projects · Ctrl+B to only show current\n\
             \x20 branch · Space to preview · Ctrl+R to rename · Type to search\n\
             \x20 · Esc to close\n",
        );
        assert_eq!(read_screen(&at_65), Screen::Question);
        // "Esc" ends a row.
        let at_47 = panel(
            "  Ctrl+A to show all projects · Ctrl+B to\n\
             \x20 only show current branch · Space to preview\n\
             \x20 · Ctrl+R to rename · Type to search · Esc\n\
             \x20 to close\n",
        );
        assert_eq!(read_screen(&at_47), Screen::Question);
        // "Esc to" ends a row.
        let at_48 = panel(
            "  Ctrl+A to show all projects · Ctrl+B to only\n\
             \x20 show current branch · Space to preview ·\n\
             \x20 Ctrl+R to rename · Type to search · Esc to\n\
             \x20 close\n",
        );
        assert_eq!(read_screen(&at_48), Screen::Question);
        let of_2_1_322 = panel(
            "     Ctrl+A to show all projects · Ctrl+B to only show current\n\
             \x20    branch · Space to preview · Ctrl+R to rename · Type to search\n\
             \x20    · Esc to cancel\n",
        );
        assert_eq!(read_screen(&of_2_1_322), Screen::Question);
        // A folded sentence that names the keys and Claude's footer folded
        // are still no hints.
        let sentence = rows("● Done.\n\n● To leave the list press Esc\n  to cancel, or Enter\n  to confirm.\n");
        assert_eq!(read_screen(&sentence), Screen::Other);
        let footer = rows("● Done.\n\n  ⏵⏵ bypass permissions on · esc\n  to interrupt\n");
        assert_eq!(read_screen(&footer), Screen::Other);
    }

    #[test]
    fn only_claudes_own_spinner_row_tells_work() {
        // A reply's rows are indented; one that quotes Claude's spinner row
        // doesn't mean Claude works.
        let quoted = rows(&format!(
            "● While it works the screen shows:\n  ✻ Flowing… (12s · thinking)\n{RULE}\n❯\n{RULE}\n  ⏵⏵ bypass permissions on (shift+tab to cycle)\n"
        ));
        assert!(matches!(
            read_screen(&quoted),
            Screen::Prompt { working: false, .. }
        ));
        let spinning = rows(&format!(
            "✻ Flowing… (12s · thinking)\n{RULE}\n❯\n{RULE}\n  ⏵⏵ bypass permissions on (shift+tab to cycle)\n"
        ));
        assert!(matches!(
            read_screen(&spinning),
            Screen::Prompt { working: true, .. }
        ));
        // Claude Code 2.1.309 thinking, at the start of the row with both
        // renderers.
        let thinking = screen_2_1_309(
            &[
                &BANNER_2_1_309[..],
                &[
                    (6, "❯ Think for 8 seconds. Then say only thought"),
                    (34, "✻ Proofing…"),
                    (
                        35,
                        "                                                                                                    ◐ medium · /effort",
                    ),
                    (36, "─"),
                    (37, "❯"),
                    (38, "─"),
                    (
                        39,
                        "  ⏵⏵ bypass permissions on (shift+tab to cycle) · esc to interrupt · ← for agents",
                    ),
                ],
            ]
            .concat(),
        );
        assert!(matches!(
            read_screen(&thinking),
            Screen::Prompt { working: true, .. }
        ));
    }

    /// The footers of Claude Code 2.1.322 in tabs of several widths, as
    /// `footer_probe.py` read them on 2026-11-19: only one that shows all
    /// Claude put in it tells, by having no "esc to interrupt", that Claude
    /// is idle.
    #[test]
    fn a_cut_footer_does_not_tell_that_claude_is_idle() {
        let mode = "  ⏵⏵ bypass permissions on (shift+tab to cycle)";
        // While Claude works and while it is idle, the same rows.
        assert!(!footer_row_is_whole("  ⏵⏵ bypass permissions on", 30));
        assert!(!footer_row_is_whole("  ⏵⏵ bypass permissions on (shift+tab to", 44));
        assert!(!footer_row_is_whole(mode, 50));
        assert!(!footer_row_is_whole(&format!("{mode} ·"), 52));
        // Idle, with background sessions on the host: what comes after
        // "←…" is not known.
        assert!(!footer_row_is_whole(&format!("{mode} · ←…"), 54));
        assert!(!footer_row_is_whole(&format!("{mode} · ← for a…"), 60));
        // From 54 columns a working Claude shows "e…" at least, so the
        // mode alone is all there is.
        assert!(footer_row_is_whole(mode, 54));
        assert!(footer_row_is_whole(&format!("{mode} · ← for agents"), 66));
        assert!(footer_row_is_whole("  ⏸ plan mode on (shift+tab to cycle)", 52));

        // The screen 0.2 s into a turn in a tab of 52 columns: the reply's
        // text comes in, with no spinner row.
        let rule = "─".repeat(52);
        let streaming = rows(&format!(
            "  Ran 1 shell command\n\n● Step 2: streamed line 0 of the work that Claude\n  does here.\n\n{rule}\n❯\n{rule}\n{mode} ·\n"
        ));
        assert!(matches!(
            read_screen(&streaming),
            Screen::Prompt {
                working: false,
                footer_whole: false,
                ..
            }
        ));
        // With a plugin's note above the mode and a status line under it.
        let wide = rows(&format!(
            "● Done.\n\n{RULE}\n❯\n{RULE}\n  ⚠ bedrock-tools: Language coach: checking…\n{mode}\n    opus-5-5[1m] · master · 0 turns\n"
        ));
        assert!(matches!(
            read_screen(&wide),
            Screen::Prompt {
                working: false,
                footer_whole: true,
                ..
            }
        ));
    }

    /// While a background agent runs, Claude Code 2.1.309 takes a message at
    /// once as a new turn and Escape does nothing, so the box treats Claude
    /// as idle: Send, and nothing held back. The session's registry says
    /// busy meanwhile, which the sidebar's row shows.
    #[test]
    fn waiting_for_a_background_agent_reads_as_idle() {
        let waiting = screen_2_1_309(
            &[
                &BANNER_2_1_309[..],
                &[
                    (12, "❯ Start a background agent. Then say only launched"),
                    (14, "● Agent(Background helper)"),
                    (15, "  ⎿  Backgrounded agent (↓ to manage · ctrl+o to expand)"),
                    (17, "● launched"),
                    (19, "✻ Waiting for 1 background agent to finish"),
                    (33, "─"),
                    (34, "❯"),
                    (35, "─"),
                    (
                        36,
                        "  ⏵⏵ bypass permissions on (shift+tab to cycle) · ↓ to manage",
                    ),
                    (38, "  ● main"),
                    (
                        39,
                        "  ◯ general-purpose  Background helper                                                                              7s",
                    ),
                ],
            ]
            .concat(),
        );
        let screen = read_screen(&waiting);
        assert!(
            matches!(
                screen,
                Screen::Prompt {
                    working: false,
                    waits_for_agents: true,
                    mode: Some(Mode::BypassPermissions),
                    ..
                }
            ),
            "{screen:?}"
        );

        // In a tab of 52 columns, whose footer is cut, and one of 30, which
        // folds the row; with workflows, as Claude Code 2.1.328 words it.
        let waits = |above: &str, width: usize| {
            let rule = "─".repeat(width);
            let screen = read_screen(&rows(&format!(
                "{above}\n\n{rule}\n❯\n{rule}\n  ⏵⏵ bypass permissions on (shift+tab to cycle) ·\n"
            )));
            matches!(
                screen,
                Screen::Prompt {
                    working: false,
                    footer_whole: false,
                    waits_for_agents: true,
                    ..
                }
            )
        };
        assert!(waits("● launched\n\n✻ Waiting for 1 background agent to finish", 52));
        assert!(waits("● launched\n\n✻ Waiting for 1 background\n  agent to finish", 30));
        assert!(waits(
            "✻ Waiting for 2 background agents and 1 dynamic workflow to\n  finish",
            52
        ));
        // The row of a turn that ended otherwise, and a spinner row.
        assert!(!waits("● Done.\n\n✻ Sautéed for 2s · done 10:57 PM", 52));
        assert!(!is_agents_wait_row("✻ Waiting for the build…"));
        // A later turn goes on under the row, which stays where it was: a
        // message of yours, and the reply's text coming in.
        assert!(!waits(
            "✻ Waiting for 1 background agent to finish\n\n❯ And now?\n\n● Step 2: streamed line 0 of the work that Claude\n  does here.",
            52
        ));
        // A reply that quotes the row is indented.
        assert!(!waits("● It said:\n  ✻ Waiting for 1 background agent to finish", 52));
    }

    #[test]
    fn leaves_out_images_that_lost_their_picture() {
        assert_eq!(
            without_lost_images("keep [@Image](zed:///agent/pasted-image?name=Image)  say it"),
            ("keep   say it".to_string(), 1)
        );
        assert_eq!(
            without_lost_images("no images"),
            ("no images".to_string(), 0)
        );
    }

    #[test]
    fn a_very_narrow_input_row_is_read() {
        // About 10 columns: the session's name on the upper rule is cut
        // in the middle, and only "⏵⏵" is left of the footer.
        let screen = rows("● OK\n\nb3 … ─\n❯\n──────────\n  ⏵⏵\n");
        assert!(
            matches!(read_screen(&screen), Screen::Prompt { .. }),
            "{:?}",
            read_screen(&screen)
        );
    }

    #[test]
    fn a_files_mention_is_not_the_start_of_another() {
        let token = "@/p/config.yaml";
        let tokens = vec![token.to_string(), "@/p/config.yaml.bak".to_string()];
        let text = "see @/p/config.yaml.bak and @/p/config.yaml, then @/p/config.yaml.";
        assert_eq!(whole_mentions(text, token, &tokens).count(), 2);
        assert_eq!(
            replace_whole_mentions(text, token, &tokens, "@/up/1"),
            "see @/p/config.yaml.bak and @/up/1, then @/up/1."
        );
        assert_eq!(whole_mentions("@/p/config.yaml.bak", token, &tokens).count(), 0);
        assert_eq!(
            whole_mentions("@/p/config.yaml.bak", "@/p/config.yaml.bak", &tokens).count(),
            1
        );
        // A comma can be part of a file's name.
        let short = "@/Users/me/a.txt";
        let tokens = vec![short.to_string(), "@/Users/me/a.txt,backup".to_string()];
        assert_eq!(whole_mentions("@/Users/me/a.txt,backup", short, &tokens).count(), 0);
        assert_eq!(whole_mentions("@/Users/me/a.txt, and more", short, &tokens).count(), 1);
    }

    #[test]
    fn a_files_mention_followed_by_chinese_still_counts() {
        let token = "@/Users/me/logs/app.log";
        let tokens = vec![token.to_string()];
        for text in [
            "@/Users/me/logs/app.log，帮我看看为什么报错",
            "@/Users/me/logs/app.log里的报错",
            "看 @/Users/me/logs/app.log。",
            "（@/Users/me/logs/app.log）",
        ] {
            assert_eq!(whole_mentions(text, token, &tokens).count(), 1, "{text}");
        }
        assert_eq!(
            replace_whole_mentions("@/Users/me/logs/app.log，帮我看看", token, &tokens, "@/up/1"),
            "@/up/1，帮我看看"
        );
    }

    #[test]
    fn the_previews_input_box_is_known_by_its_rows() {
        // At 20 columns the script folds its hint the way `fold -s -w 19`
        // does (its output, copied).
        let rule = "─".repeat(19);
        let narrow = rows(&format!(
            "● Done.\n{rule}\n❯ \n{rule}\n  Claude starts \nwhen you send a \nmessage\n  ctrl+v to paste \nan image\n"
        ));
        assert!(preview_shows_hint(&narrow));
        assert_eq!(
            preview_input_rows(&narrow),
            Some(crate::preview::input_rows(20))
        );
        // A conversation quoting the hint, before the script drew its own
        // input row, also with the rule it draws above it.
        let quoted = rows(
            "● The preview's hint reads\n  Claude starts when you send a message · ctrl+v to paste an image\n",
        );
        assert!(!preview_shows_hint(&quoted));
        let quoted_above_rule = rows(&format!(
            "● The preview's hint reads\n  Claude starts when you send a message · ctrl+v to paste an image\n{RULE}\n"
        ));
        assert!(!preview_shows_hint(&quoted_above_rule));
        assert_eq!(preview_input_rows(&quoted_above_rule), None);
        // The script's own box under such a conversation counts.
        let below = rows(&format!(
            "● Claude starts when you send a message\n{RULE}\n❯ \n{RULE}\n  Claude starts when you send a message\n"
        ));
        assert!(preview_shows_hint(&below));
        assert_eq!(preview_input_rows(&below), Some(4));
    }

    #[test]
    fn a_narrow_list_of_sessions_is_known() {
        let narrow = rows(&format!(
            "  ● say only OK\n{RULE}\n❯ describe a task for a\n  new session\n{RULE}\n  enter to open · ? for\n  shortcuts\n"
        ));
        assert!(is_session_list(&narrow));
        assert_eq!(read_screen(&narrow), Screen::Other);
        // About 30 columns, after /exit and after the session ended.
        let returned = rows(&format!(
            "Completed\n  current session  40 fr…  38s\n\n{RULE}\n❯ describe a task for a new\nsession\n{RULE}\n  enter to return · ? for sho…\n"
        ));
        assert!(is_session_list(&returned));
        let ended = rows(&format!(
            "Completed\n\n{RULE}\n❯ describe a task for a new\nsession\n{RULE}\n  That session ended — back t…\n"
        ));
        assert!(is_session_list(&ended));
        let stopped = rows(&format!(
            "Background sessions\n{RULE}\n❯ describe a task for a new session\n{RULE}\n  That session was stopped — back to the list\n"
        ));
        assert!(is_session_list(&stopped));
        let replying = rows(&format!(
            "Background sessions\n{RULE}\n❯ \n{RULE}\n  enter to return · space to reply · ctrl+x to delete · ? for shortcuts\n"
        ));
        assert!(is_session_list(&replying));
        let prompt = rows(&format!(
            "● OK\n{RULE}\n❯ \n{RULE}\n  ⏵⏵ bypass permissions on (shift+tab to cycle)\n"
        ));
        assert!(!is_session_list(&prompt));
        // A reply that has the words of the list.
        let reply = rows(&format!(
            "● Then go back to the list and pick one.\n{RULE}\n❯ \n{RULE}\n  ⏵⏵ bypass permissions on (shift+tab to cycle)\n"
        ));
        assert!(!is_session_list(&reply));
        assert!(matches!(read_screen(&reply), Screen::Prompt { .. }));
        // A reply about this sidebar, quoting the list's placeholder and
        // footer above Claude's own input row.
        let about_the_list = rows(&format!(
            "● The list shows\n  ❯ describe a task for a new session\n  and its footer says enter to open · ? for shortcuts.\n  That is all.\n\n{RULE}\n❯ \n{RULE}\n  ⏵⏵ bypass permissions on (shift+tab to cycle)\n"
        ));
        assert!(!is_session_list(&about_the_list));
        assert!(matches!(read_screen(&about_the_list), Screen::Prompt { .. }));
        // A reply that ends with the quoted placeholder, right above
        // Claude's own input row.
        let quoting = rows(&format!(
            "● The list's input row reads\n  ❯ describe a task for a new session\n{RULE}\n❯ \n{RULE}\n  ⏵⏵ bypass permissions on (shift+tab to cycle)\n"
        ));
        assert!(!is_session_list(&quoting));
        assert!(matches!(read_screen(&quoting), Screen::Prompt { .. }));
        // 12 columns (Claude 2.1.302): the placeholder folds over three rows
        // and the footer is cut; one with a folded footer counts too.
        let rule = "─".repeat(12);
        let twelve = rows(&format!(
            "  sections\n  above so\n  you know\n  when it\n  needs you.\n\n{rule}\n❯ describe a\ntask for a\nnew session\n{rule}\n  enter to …\n"
        ));
        assert!(is_session_list(&twelve));
        let folded = rows(&format!(
            "  needs you.\n\n{rule}\n❯ \n{rule}\n  enter to\n  return ·\n  space to\n  reply · ?\n  for\n  shortcuts\n"
        ));
        assert!(is_session_list(&folded));
    }

    #[test]
    fn a_cut_mode_is_still_read() {
        assert_eq!(
            Mode::in_footer("  ⏵⏵ bypass …"),
            Some(Mode::BypassPermissions)
        );
        assert_eq!(
            Mode::in_footer("⏸ plan mode on (shift+tab to cycle)"),
            Some(Mode::Plan)
        );
        assert_eq!(Mode::in_footer("⏵⏵ accept…"), Some(Mode::AcceptEdits));
        assert_eq!(Mode::in_footer("⏵⏵ something else"), None);
        // A narrow terminal cuts the footer.
        assert_eq!(Mode::in_footer("⏵⏵ by"), Some(Mode::BypassPermissions));
        assert_eq!(Mode::in_footer("⏵⏵ a"), None);
        assert!(Mode::cut_off_footer("  ⏵⏵"));
        assert!(Mode::cut_off_footer("⏵⏵ b…"));
        assert!(!Mode::cut_off_footer("⏵⏵ by"));
        assert!(!Mode::cut_off_footer("? for shortcuts"));
    }

    #[test]
    fn a_message_is_pasted_in_pieces_claude_takes_as_typed() {
        assert_eq!(paste_pieces("one line "), ["one line "]);
        assert_eq!(
            paste_pieces("a\nb\nc\nd\ne "),
            ["a\nb", "\nc", "\nd", "\ne "]
        );
        let long = "好".repeat(PASTE_PIECE_CHARS * 2 + 5);
        let pieces = paste_pieces(&long);
        assert_eq!(
            pieces.iter().map(|piece| piece.chars().count()).collect::<Vec<_>>(),
            [PASTE_PIECE_CHARS, PASTE_PIECE_CHARS, 5]
        );
        assert_eq!(pieces.concat(), long);
        assert!(paste_pieces("").is_empty());
    }

    /// Claude Code 2.1.330 puts a paste with a line that ends as an image
    /// file's name into its input row later than the pastes behind it,
    /// and drops the Enter (`paste_pieces`): the owner's message of
    /// 2026-11-23, the first here, stayed in the row with its last line
    /// first. Written as the box wrote them then, in a terminal outside
    /// Zed, 10 of 11 shapes of message stayed in the row ("see
    /// /tmp/…-0.png and tell me" went); cut inside the extension, 11 of
    /// 11 went.
    #[test]
    fn no_paste_holds_an_image_files_name_whole() {
        let a = "/tmp/zed-uploads-1000/image-1795429239742-0.png";
        let b = "/tmp/zed-uploads-1000/image-1795429239789-1.png";
        let owners = format!("hacker： @{a} \nnormal usage: @{b} \n\nadd these images to that ");
        assert_eq!(
            paste_pieces(&owners),
            [
                "hacker： @/tmp/zed-uploads-1000/image-1795429239742-0.p",
                "ng \nnormal usage: @/tmp/zed-uploads-1000/image-1795429239789-1.p",
                "ng \n",
                "\nadd these images to that ",
            ]
        );
        assert_eq!(paste_pieces("look at pimg.png "), ["look at pimg.p", "ng "]);
        assert_eq!(
            paste_pieces("see a.JPG b.jpeg c.gif d.webp "),
            ["see a.J", "PG b.jp", "eg c.g", "if d.we", "bp "]
        );
        assert_eq!(paste_pieces("\"my pimg.png\" "), ["\"my pimg.p", "ng\" "]);
        // The limit of 400 characters would end a piece behind "shot.png".
        let at_the_limit = format!("{}shot.png, and more ", "x".repeat(PASTE_PIECE_CHARS - 8));
        assert_eq!(
            paste_pieces(&at_the_limit)
                .iter()
                .map(|piece| piece.chars().count())
                .collect::<Vec<_>>(),
            [PASTE_PIECE_CHARS - 2, 13]
        );
        // What Claude would read as a file: a word that ends so, with or
        // without a closing quote.
        let reads = |piece: &str| {
            piece.split_whitespace().any(|word| {
                let word = word.trim_end_matches(['"', '\'']).to_ascii_lowercase();
                IMAGE_EXTENSIONS.iter().any(|extension| word.ends_with(extension))
            })
        };
        for message in [
            owners.as_str(),
            &format!("what is this @{a} "),
            "look at pimg.png ",
            "look at @pimg.png ",
            "\"my pimg.png\" ",
            "my\\ pimg.png ",
            &format!("@{a}\n@{b}\ncompare the two "),
            &format!("first line\n@{a}\nthird line\nfourth line\n@{b} "),
            &format!("see {a} and tell me "),
            "look at pimg.JPG ",
            &format!("line one\nline two\nline three\nline four\nline five ends with @{a} "),
            "compare pimg.png pimg2.png ",
            &format!("{a} @{b} "),
            "/review shot.png",
            &at_the_limit,
            &format!("{} ", "shot.png, ".repeat(100)),
        ] {
            let pieces = paste_pieces(message);
            assert_eq!(pieces.concat(), message);
            for piece in pieces {
                assert!(!reads(piece), "{piece:?} of {message:?}");
                assert!(
                    !IMAGE_EXTENSIONS
                        .iter()
                        .any(|extension| piece.to_ascii_lowercase().contains(extension)),
                    "{piece:?} of {message:?}"
                );
                assert!(piece.chars().count() <= PASTE_PIECE_CHARS, "{piece:?}");
                assert!(piece.matches('\n').count() < PASTE_PIECE_LINES, "{piece:?}");
            }
        }
        // A message of image files' paths alone goes whole: Claude makes
        // "[Image #1]" of a path it can read.
        for message in [
            "./pimg.png ",
            &format!("{a} {b} "),
            "~/a.png\n./b.JPG ",
            "/tmp/alpha/Screenshot 2026-11-23 at 19.20.39.png ",
        ] {
            assert_eq!(paste_pieces(message), [message]);
        }
        // A bare name is no path, nor is a sentence without blanks.
        assert_eq!(paste_pieces("pimg.png "), ["pimg.p", "ng "]);
        assert_eq!(paste_pieces("看这个文件a.png "), ["看这个文件a.p", "ng "]);
    }

    #[test]
    fn a_final_mention_gets_a_space_so_enter_sends() {
        assert_eq!(
            for_claude_input("explain @src/main.rs\n"),
            "explain @src/main.rs "
        );
        assert_eq!(
            for_claude_input("@/tmp/zed-uploads/a.png"),
            "@/tmp/zed-uploads/a.png "
        );
        assert_eq!(
            for_claude_input("see @\"my dir/a b.rs\"#L5"),
            "see @\"my dir/a b.rs\"#L5 "
        );
        assert_eq!(
            for_claude_input("what does @src/main.rs do?"),
            "what does @src/main.rs do?"
        );
        assert_eq!(for_claude_input("  /context "), "/context");
        // The first line's indentation stays in a message of several lines.
        assert_eq!(
            for_claude_input("\n    indented first line\nsecond\n"),
            "    indented first line\nsecond"
        );
        assert_eq!(for_claude_input("\n   one line  "), "one line");
    }

    #[test]
    fn reads_the_model_from_claudes_banner() {
        let opus = rows(
            " ▐▛███▜▌   Claude Code v2.1.301\n▝▜█████▛▘  Opus 5.5 (1M context) with xhigh e…\n  ▘▘ ▝▝    ~/ib-test\n",
        );
        assert_eq!(
            banner_model_name(&opus).as_deref(),
            Some("Opus 5.5 (1M context)")
        );
        let haiku =
            rows("  ▗ ▗   ▖ ▖  Claude Code v2.1.301\n             Haiku 4.5 · Amazon Bedrock\n");
        assert_eq!(banner_model_name(&haiku).as_deref(), Some("Haiku 4.5"));
        assert_eq!(banner_model_name(&rows("● Done.\n")), None);
        let narrow = rows(
            "           Claude Code\n ▐▛███▛█   v2.1.301\n▝▜██████▀  Haiku 4.5\n ▝▝   ▝▝   Amazon Bedrock\n",
        );
        assert_eq!(banner_model_name(&narrow).as_deref(), Some("Haiku 4.5"));
        // About 30 columns: the folder wraps too, and the picture starts at
        // the model's row.
        let narrower = rows(
            "           Claude Code\n           v2.1.302\n ▐▛███▜▌   Haiku 4.5\n▝▜█████▛▘  Amazon Bedrock\n  ▘▘ ▝▝    /…/e2e-sb/s6/l/alph\n           a\n",
        );
        assert_eq!(banner_model_name(&narrower).as_deref(), Some("Haiku 4.5"));
        let cut = rows("           Claude Code v2.1.301\n ▐▛███▛█   Opus 5.5 (1M contex…\n");
        assert_eq!(banner_model_name(&cut), None);
        let wrapped = rows("           Claude Code v2.1.301\n ▐▛███▛█   Opus 5.5 (1M context) w\n");
        assert_eq!(banner_model_name(&wrapped), None);
        let notice = rows(
            "Claude Code's fullscreen renderer\n           Claude Code v2.1.301\n ▐▛███▛█   Haiku 4.5\n● See Claude Code v2.1.300\n  notes\n",
        );
        assert_eq!(banner_model_name(&notice).as_deref(), Some("Haiku 4.5"));
        // A line of the conversation that wraps right after "Claude Code".
        let prose = rows(
            "● The message box pastes each message into Claude Code\n  in one go, so typing over SSH does not wait for the host.\n",
        );
        assert_eq!(banner_model_name(&prose), None);
    }

    #[test]
    fn reads_what_waits_in_claudes_input_row() {
        let screen = rows(&format!(
            "{RULE}\n❯\u{a0}line one\n  line two\n{RULE}\n  ⏵⏵ bypass permissions on (shift+tab to cycle)\n"
        ));
        assert!(
            matches!(read_screen(&screen), Screen::Prompt { ref input, .. } if input == "line one\nline two")
        );
        // A session's name in the rule above, which a narrow tab cuts.
        let named = rows(&format!(
            " this-is-a-long-session-name ─\n❯\n{RULE}\n  ⏵⏵ bypass permissions on (shift+tab to cycle)\n"
        ));
        assert!(
            matches!(read_screen(&named), Screen::Prompt { rows: 4, ref input, .. } if input.is_empty())
        );
        // A long paste, which Claude folds.
        let pasted = rows(&format!(
            "{RULE}\n❯ [Pasted text #2 +12 lines]\n{RULE}\n  paste again to expand\n"
        ));
        assert!(matches!(read_screen(&pasted), Screen::Prompt { .. }));
        // A long message Claude put back after a stop.
        let long_rows = (2..=10)
            .map(|line| format!("  row {line}\n"))
            .collect::<String>();
        let put_back = rows(&format!(
            "● Done.\n{RULE}\n❯ 1. row 1\n{long_rows}{RULE}\n  ⏵⏵ bypass permissions on (shift+tab to cycle)\n"
        ));
        assert!(matches!(
            read_screen(&put_back),
            Screen::Prompt { rows: 13, ref input, .. } if input.lines().count() == 10 && input.starts_with("1. row 1")
        ));
        // Claude's hint in its empty input row while a message is queued.
        let queued = rows(&format!(
            "{RULE}\n❯\u{a0}Press up to edit queued messages\n{RULE}\n  ⏵⏵ bypass permissions on (shift+tab to cycle)\n"
        ));
        assert!(
            matches!(read_screen(&queued), Screen::Prompt { ref input, .. } if input.is_empty())
        );
        // Agents running in the background, listed under the footer.
        let agents = rows(&format!(
            "{RULE}\n❯\n{RULE}\n  ⏵⏵ bypass permissions on (shift+tab to cycle)\n    opus-5-5[1m] · main\n\n  ● main\n  ○ Explore the repo · 12s\n  ○ Read the docs · 8s\n  ○ Run the tests · 3s\n"
        ));
        assert!(matches!(
            read_screen(&agents),
            Screen::Prompt {
                mode: Some(Mode::BypassPermissions),
                list_rows: 5,
                ..
            }
        ));
    }

    #[test]
    fn claudes_notes_above_the_input_row_stay_out_of_view() {
        let blank_above = |above: &str| {
            let screen = rows(&format!(
                "● Done.\n{above}{RULE}\n❯\n{RULE}\n  ⏵⏵ bypass permissions on · 3 agents · /tasks to see all\n"
            ));
            let Screen::Prompt { blank_above, .. } = read_screen(&screen) else {
                panic!("no input row");
            };
            blank_above
        };
        let note = "                         Ctrl+Y to paste deleted text\n";
        // The row of notes counts the same with a note and without.
        assert_eq!(blank_above(note), 1);
        assert_eq!(blank_above("\n"), 1);
        assert_eq!(blank_above(&format!("\n{note}")), 2);
        assert_eq!(
            blank_above("         ✔ Update installed · Ctrl+Y to paste deleted text\n"),
            1
        );
        assert_eq!(blank_above(""), 0);
        assert_eq!(blank_above("  ⎿  Read 3 files\n"), 0);
    }

    #[test]
    fn reads_a_plugins_note() {
        let screen = rows(&format!(
            "{RULE}\n❯\n{RULE}\n  ⚠ bedrock-tools: Language coach: checking…\n  ⏵⏵ bypass permissions on (shift+tab to cycle)\n    opus-5-5[1m] · main · 3 turns\n"
        ));
        let Screen::Prompt { plugin_note, .. } = read_screen(&screen) else {
            panic!("no input row");
        };
        assert_eq!(plugin_note, "bedrock-tools: Language coach: checking…");
    }

    #[test]
    fn reads_the_model_picked_in_claudes_picker() {
        assert_eq!(
            picked_model_name("  ⎿  Set model to Haiku 4.5 for this session only").as_deref(),
            Some("Haiku 4.5")
        );
        assert_eq!(
            picked_model_name("  ⎿  Set model to Opus 5.5 (1M context) and saved as your")
                .as_deref(),
            Some("Opus 5.5 (1M context)")
        );
        assert_eq!(picked_model_name("  ⎿  Kept model as Haiku 4.5"), None);
    }

    #[test]
    fn a_long_input_row_is_counted_whole() {
        let screen = rows(&format!(
            "{RULE}\n❯ line one\n  line two\n  line three\n  line four\n{RULE}\n  ⏵⏵ accept edits on (shift+tab to cycle)\n"
        ));
        assert!(matches!(
            read_screen(&screen),
            Screen::Prompt {
                rows: 7,
                mode: Some(Mode::AcceptEdits),
                ..
            }
        ));
    }

    #[test]
    fn a_tall_input_row_that_shows_its_end_is_read() {
        let screen = rows(&format!(
            "● Done.\n                 ctrl+g to edit in Vim\n─── ↑ 102 more {RULE}\n      x101 = compute(101)\n  x104 = compute(104)\n{RULE}\n  ⏵⏵ bypass permissions on (shift+tab to cycle)\n"
        ));
        assert!(matches!(
            read_screen(&screen),
            Screen::Prompt { rows: 5, ref input, .. } if input == "x101 = compute(101)\nx104 = compute(104)"
        ));
    }

    #[test]
    fn mentions_read_the_way_claude_does() {
        assert_eq!(mention("src/main.rs", None), "@src/main.rs");
        assert_eq!(mention("my dir/pic.png", None), "@\"my dir/pic.png\"");
        assert_eq!(mention("src/main.rs", Some(4..=5)), "@src/main.rs#L5-6");
        assert_eq!(mention("src/main.rs", Some(9..=9)), "@src/main.rs#L10");
        assert_eq!(
            session_path(
                Path::new("/w/proj/src/a.rs"),
                Some(Path::new("/w/proj")),
                PathStyle::Unix
            ),
            "src/a.rs"
        );
        assert_eq!(
            session_path(
                Path::new("/tmp/x.png"),
                Some(Path::new("/w/proj")),
                PathStyle::Unix
            ),
            "/tmp/x.png"
        );
        let mut text = "see".to_string();
        push_mention(&mut text, "@a.rs");
        assert_eq!(text, "see @a.rs");
        let mut text = "see ".to_string();
        push_mention(&mut text, "@a.rs");
        assert_eq!(text, "see @a.rs");
    }
}

#[cfg(test)]
mod box_tests {
    use super::*;
    use fs::FakeFs;
    use gpui::{TestAppContext, VisualTestContext};
    use editor::MultiBufferOffset;
    use terminal::terminal_settings::{AlternateScroll, CursorShape};
    use workspace::{AppState, MultiWorkspace};

    const RULE: &str = "────────────────────────────────────────────────────────";

    /// A Claude tab of a local project, with a terminal that shows what the
    /// test writes, and its message box.
    async fn open_box(
        cx: &mut TestAppContext,
    ) -> (
        Entity<ClaudeInput>,
        Entity<Terminal>,
        Entity<TerminalView>,
        VisualTestContext,
    ) {
        open_tab(false, cx).await
    }

    async fn open_tab(
        preview: bool,
        cx: &mut TestAppContext,
    ) -> (
        Entity<ClaudeInput>,
        Entity<Terminal>,
        Entity<TerminalView>,
        VisualTestContext,
    ) {
        open_tab_with(|context| context.preview = preview, cx).await
    }

    /// [`open_box`] for a tab the sidebar tells more about.
    async fn open_tab_with(
        tell: impl FnOnce(&mut InputContext),
        cx: &mut TestAppContext,
    ) -> (
        Entity<ClaudeInput>,
        Entity<Terminal>,
        Entity<TerminalView>,
        VisualTestContext,
    ) {
        // The project these tests make reads Zed's folders, which the
        // sidebar's tests in the same process must set first.
        crate::tests::clicks::isolate_data_dir();
        let app_state = cx.update(|cx| {
            let app_state = AppState::test(cx);
            release_channel::init(semver::Version::new(0, 0, 0), cx);
            editor::init(cx);
            terminal_view::init(cx);
            ClaudeSessionStore::init_global(cx);
            cx.bind_keys(
                settings::KeymapFile::load_asset_allow_partial_failure(
                    settings::DEFAULT_KEYMAP_PATH,
                    cx,
                )
                .unwrap(),
            );
            app_state
        });
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            util::path!("/root"),
            serde_json::json!({ "a.rs": "fn a() {}" }),
        )
        .await;
        let project = Project::test(fs, [util::path!("/root").as_ref()], cx).await;
        drop(app_state);
        let window =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = window
            .read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone())
            .unwrap();
        let mut cx = VisualTestContext::from_window(window.into(), cx);
        let (terminal, view) = cx.update(|window, cx| {
            let terminal = cx.new(|cx| {
                terminal::TerminalBuilder::new_display_only(
                    CursorShape::default(),
                    AlternateScroll::On,
                    None,
                    0,
                    cx.background_executor(),
                    PathStyle::local(),
                )
                .subscribe(cx)
            });
            let view = cx.new(|cx| {
                TerminalView::new(
                    terminal.clone(),
                    workspace.downgrade(),
                    None,
                    project.downgrade(),
                    window,
                    cx,
                )
            });
            workspace.update(cx, |workspace, cx| {
                workspace.active_pane().update(cx, |pane, cx| {
                    pane.add_item(Box::new(view.clone()), true, true, None, window, cx)
                })
            });
            (terminal, view)
        });
        let input = cx.update(|window, cx| {
            let mut context = InputContext {
                workspace: workspace.downgrade(),
                project: project.clone(),
                terminal: terminal.clone(),
                terminal_view: view.downgrade(),
                store: ClaudeSessionStore::global(cx),
                host: None,
                // No such folder here, so no `claude` runs for the
                // commands.
                cwd: PathBuf::from(util::path!("/root")),
                preview: false,
                session_id: Rc::new(|_| None),
                agent: Rc::new(|_| claude_sessions::Agent::Claude),
                reopen: Rc::new(|_, _| {}),
            };
            tell(&mut context);
            ClaudeInput::attach(context, window, cx).unwrap()
        });
        cx.update(|window, cx| {
            let _ = window.draw(cx);
            input
                .read(cx)
                .message_editor
                .focus_handle(cx)
                .focus(window, cx);
        });
        cx.run_until_parked();
        (input, terminal, view, cx)
    }

    /// Draws `rows` at the bottom of the terminal, the way Claude does.
    fn show(rows: &str, terminal: &Entity<Terminal>, cx: &mut VisualTestContext) {
        terminal.update(cx, |terminal, cx| {
            terminal.write_output(b"\x1b[2J\x1b[H", cx);
            terminal.write_output("\n".repeat(60).as_bytes(), cx);
            terminal.write_output(rows.trim_end().as_bytes(), cx);
        });
        cx.run_until_parked();
        cx.executor().advance_clock(SCREEN_SETTLE * 2);
        cx.run_until_parked();
        cx.update(|window, cx| {
            let _ = window.draw(cx);
        });
    }

    fn prompt(footer: &str) -> String {
        format!("● Done.\n{RULE}\n❯ \n{RULE}\n  {footer}\n")
    }

    /// Claude's idle screen with `message` in its conversation: Claude took
    /// it. The box lets the next message go once it has such a sign of the
    /// one before, see `submit`.
    fn took(message: &str) -> String {
        format!(
            "❯ {message}\n● Done.\n{RULE}\n❯ \n{RULE}\n  ⏵⏵ bypass permissions on (shift+tab to cycle)\n"
        )
    }

    fn sent(terminal: &Entity<Terminal>, cx: &mut VisualTestContext) -> Vec<String> {
        let mut sent = PLAYED.take();
        sent.extend(terminal.update(cx, |terminal, _| {
            terminal
                .take_input_log()
                .into_iter()
                .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
        }));
        sent
    }

    thread_local! {
        /// What [`pass_time`] read of the terminal's input while it drew
        /// Claude's screens, for [`sent`] to return with the rest.
        static PLAYED: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
    }

    #[gpui::test]
    async fn the_background_list_hides_with_the_input_row(cx: &mut TestAppContext) {
        let (_input, terminal, view, mut cx) = open_box(cx).await;
        show(
            &format!(
                "● Done.\n{RULE}\n❯ \n{RULE}\n  ⏵⏵ bypass permissions on (shift+tab to cycle) · ← 8 agents\n    opus-5-5[1m] · main\n\n  ○ claude-box-sidebar-linux-r11 · 0/3 · 49m24s\n"
            ),
            &terminal,
            &mut cx,
        );
        view.read_with(&cx, |view, _| {
            assert_eq!(
                view.bottom_clip(),
                BottomClip {
                    extra_rows: 9,
                    hidden_rows: 7
                }
            );
            assert_eq!(
                view.rows_above_input(),
                ["  ○ claude-box-sidebar-linux-r11 · 0/3 · 49m24s"]
            );
        });
    }

    #[gpui::test]
    async fn tab_in_an_empty_box_adds_nothing(cx: &mut TestAppContext) {
        let (input, terminal, _view, mut cx) = open_box(cx).await;
        show(
            &prompt("⏵⏵ bypass permissions on (shift+tab to cycle)"),
            &terminal,
            &mut cx,
        );
        cx.simulate_keystrokes("tab");
        cx.simulate_input("hi");
        input.read_with(&cx, |input, cx| {
            assert_eq!(
                input.message_editor.read(cx).editor().read(cx).text(cx),
                "hi"
            );
        });
    }

    #[gpui::test]
    async fn the_screen_copies_as_a_test(cx: &mut TestAppContext) {
        let (_input, terminal, _view, mut cx) = open_box(cx).await;
        show(
            &prompt("⏵⏵ bypass permissions on (shift+tab to cycle)"),
            &terminal,
            &mut cx,
        );
        cx.dispatch_action(CopyClaudeScreen);
        let copied = cx
            .update(|_, cx| cx.read_from_clipboard())
            .and_then(|item| item.text())
            .unwrap_or_default();
        assert!(copied.starts_with("// Claude Code unknown, "), "{copied}");
        assert!(copied.contains("// read_screen: Prompt {"), "{copied}");
        let rows_line = copied
            .lines()
            .find(|line| line.starts_with("let screen = rows(\""))
            .unwrap_or_default();
        assert!(rows_line.contains("\\n❯\\n"), "{copied}");
        assert!(rows_line.contains("bypass permissions on"), "{copied}");
    }

    /// The session is open in a smaller terminal too, such as on another
    /// Mac, and Claude draws it at that size.
    #[gpui::test]
    async fn a_tab_you_use_gives_the_session_its_size_again(cx: &mut TestAppContext) {
        let (input, terminal, view, mut cx) = open_box(cx).await;
        show(
            &prompt("⏵⏵ bypass permissions on (shift+tab to cycle)"),
            &terminal,
            &mut cx,
        );
        let clip = view.read_with(&cx, |view, _| view.bottom_clip());
        cx.update(|window, cx| {
            input.read(cx).message_editor.focus_handle(cx).focus(window, cx);
            window.activate_window();
        });
        cx.run_until_parked();
        // Claude's footer now ends three rows above the bottom.
        terminal.update(&mut cx, |terminal, cx| {
            terminal.write_output(b"\x1b[2J\x1b[H", cx);
            terminal.write_output("\n".repeat(60).as_bytes(), cx);
            terminal.write_output(
                format!(
                    "{}\n\n\n",
                    prompt("⏵⏵ bypass permissions on (shift+tab to cycle)").trim_end()
                )
                .as_bytes(),
                cx,
            );
        });
        let mut extra_rows = Vec::new();
        for _ in 0..15 {
            cx.executor().advance_clock(Duration::from_millis(100));
            cx.run_until_parked();
            extra_rows.push(view.read_with(&cx, |view, _| view.bottom_clip().extra_rows));
        }
        // A row less for a moment, then the rows it had.
        assert!(extra_rows.contains(&(clip.extra_rows - 1)), "{extra_rows:?}");
        assert_eq!(extra_rows.last(), Some(&clip.extra_rows), "{extra_rows:?}");

        // Another terminal takes the size again right after: this one
        // claims it back once 5 s passed since its last claim, also when
        // Claude draws nothing more in the meantime.
        terminal.update(&mut cx, |terminal, cx| {
            terminal.write_output(b"\x1b[2J\x1b[H", cx);
            terminal.write_output("\n".repeat(60).as_bytes(), cx);
            terminal.write_output(
                format!(
                    "{}\n\n\n",
                    prompt("⏵⏵ bypass permissions on (shift+tab to cycle)").trim_end()
                )
                .as_bytes(),
                cx,
            );
        });
        let mut extra_rows = Vec::new();
        for _ in 0..50 {
            cx.executor().advance_clock(Duration::from_millis(100));
            cx.run_until_parked();
            extra_rows.push(view.read_with(&cx, |view, _| view.bottom_clip().extra_rows));
        }
        assert!(extra_rows.contains(&(clip.extra_rows - 1)), "{extra_rows:?}");
        assert_eq!(extra_rows.last(), Some(&clip.extra_rows), "{extra_rows:?}");
    }

    /// A tab that watches leaves the session's size to the tab that shows
    /// it, and one that took the session back waits as after a change of
    /// size: `zed-term` gives the session this tab's size as it takes it
    /// over, and the screen is still the one drawn for the other tab.
    #[gpui::test]
    async fn a_tab_that_takes_its_session_back_waits_before_it_claims(
        cx: &mut TestAppContext,
    ) {
        let (input, terminal, view, mut cx) = open_box(cx).await;
        let footer = "⏵⏵ bypass permissions on (shift+tab to cycle)";
        show(&prompt(footer), &terminal, &mut cx);
        let clip = view.read_with(&cx, |view, _| view.bottom_clip());
        cx.update(|window, cx| {
            input.read(cx).message_editor.focus_handle(cx).focus(window, cx);
            window.activate_window();
        });
        cx.run_until_parked();
        // Claude's footer ends three rows above the bottom, as in a screen
        // drawn for a smaller terminal.
        let smaller = |title: &str, cx: &mut VisualTestContext| {
            terminal.update(cx, |terminal, cx| {
                terminal.write_output(format!("\x1b]0;{title}\x07").as_bytes(), cx);
                terminal.write_output(b"\x1b[2J\x1b[H", cx);
                terminal.write_output("\n".repeat(60).as_bytes(), cx);
                terminal.write_output(format!("{}\n\n\n", prompt(footer).trim_end()).as_bytes(), cx);
            });
        };
        let watch = |steps: usize, cx: &mut VisualTestContext| {
            let mut extra_rows = Vec::new();
            for _ in 0..steps {
                cx.executor().advance_clock(Duration::from_millis(100));
                cx.run_until_parked();
                extra_rows.push(view.read_with(cx, |view, _| view.bottom_clip().extra_rows));
            }
            extra_rows
        };

        smaller(crate::remote::WATCHING_TITLE, &mut cx);
        input.update_in(&mut cx, |input, window, cx| input.claim_size_for_you(window, cx));
        let extra_rows = watch(30, &mut cx);
        assert!(!extra_rows.contains(&(clip.extra_rows - 1)), "{extra_rows:?}");

        // It took the session back, and the focus came with the click.
        smaller("claude", &mut cx);
        input.update_in(&mut cx, |input, window, cx| input.claim_size_for_you(window, cx));
        let extra_rows = watch(8, &mut cx);
        assert!(!extra_rows.contains(&(clip.extra_rows - 1)), "{extra_rows:?}");

        // A screen that stays smaller after that is another terminal's.
        let extra_rows = watch(20, &mut cx);
        assert!(extra_rows.contains(&(clip.extra_rows - 1)), "{extra_rows:?}");
        assert_eq!(extra_rows.last(), Some(&clip.extra_rows), "{extra_rows:?}");
    }

    /// A tab you switch to gets its new size in the frame before the focus
    /// comes, and shows the screen of the size before until Claude draws
    /// again: the size reaches the session by itself.
    #[gpui::test]
    async fn a_tab_that_just_got_its_size_waits_before_it_claims(cx: &mut TestAppContext) {
        let (input, terminal, view, mut cx) = open_box(cx).await;
        show(
            &prompt("⏵⏵ bypass permissions on (shift+tab to cycle)"),
            &terminal,
            &mut cx,
        );
        // Without rows above the screen, a taller terminal gets empty rows
        // at the bottom, as Claude's screen of the size before shows.
        terminal.update(&mut cx, |terminal, cx| terminal.write_output(b"\x1b[3J", cx));
        cx.executor().advance_clock(SIZE_CLAIM_DELAY * 2);
        cx.run_until_parked();
        let clip = view.read_with(&cx, |view, _| view.bottom_clip());
        let lines = |cx: &mut VisualTestContext| {
            terminal.read_with(cx, |terminal, _| terminal.last_content().terminal_bounds.num_lines())
        };
        let before = lines(&mut cx);
        let window_size = cx.update(|window, _| window.bounds().size);
        cx.simulate_resize(gpui::size(window_size.width, window_size.height + px(120.)));
        cx.update(|window, cx| {
            let _ = window.draw(cx);
            window.activate_window();
        });
        assert!(lines(&mut cx) > before);
        input.update_in(&mut cx, |input, window, cx| input.claim_size_for_you(window, cx));
        let mut extra_rows = Vec::new();
        for _ in 0..8 {
            cx.executor().advance_clock(Duration::from_millis(100));
            cx.run_until_parked();
            extra_rows.push(view.read_with(&cx, |view, _| view.bottom_clip().extra_rows));
        }
        let screen = terminal.read_with(&cx, |terminal, _| screen_rows(terminal));
        assert!(
            input.read_with(&cx, |input, _| input.shows_smaller_screen(&screen)),
            "{screen:?}"
        );
        assert!(!extra_rows.contains(&(clip.extra_rows - 1)), "{extra_rows:?}");
    }

    /// Claude 2.1.302's fullscreen renderer keeps a row for its spinner and
    /// one for notes above the input row, and draws a short conversation at
    /// the top of the screen.
    #[gpui::test]
    async fn claudes_spinner_and_notes_leave_the_conversation_in_place(
        cx: &mut TestAppContext,
    ) {
        let (_input, terminal, view, mut cx) = open_box(cx).await;
        let footer = "  ⏵⏵ auto mode on (shift+tab to cycle) · ← 7 agents";
        let coach = "  ⚠ bedrock-tools: Language coach: checking…";
        let screen = |above: &str, footer: &str| {
            format!("● OK\n{above}{RULE}\n❯ \n{RULE}\n{footer}\n")
        };
        let idle = format!("{}\n", "\n".repeat(10));
        let working = format!("{}✻ Proofing…\n\n", "\n".repeat(9));
        let mut clips = Vec::new();
        for (above, footer) in [
            (idle.clone(), footer.to_string()),
            (working.clone(), footer.to_string()),
            (working, format!("{coach}\n{footer}")),
            (idle, footer.to_string()),
        ] {
            show(&screen(&above, &footer), &terminal, &mut cx);
            clips.push(view.read_with(&cx, |view, _| view.bottom_clip()));
        }
        // The spinner coming doesn't move the conversation; a footer row
        // that came once moves it by a row that once, and no more.
        assert_eq!(
            clips
                .iter()
                .map(|clip| (clip.extra_rows, clip.hidden_rows))
                .collect::<Vec<_>>(),
            [(6, 5), (6, 5), (6, 6), (6, 6)]
        );
    }

    /// A short conversation, under Claude's banner at the top, stays in
    /// place also when a footer row goes while Claude works.
    #[gpui::test]
    async fn a_short_conversation_stays_when_a_footer_row_goes(cx: &mut TestAppContext) {
        let (_input, terminal, view, mut cx) = open_box(cx).await;
        let banner = [
            "",
            " ▐▛███▜▌   Claude Code v2.1.302",
            "▝▜█████▛▘  Opus 5.5 (1M context)",
            "  ▘▘ ▝▝    ~/ib-test",
            "",
            "> say only OK",
            "● OK",
        ];
        let footer = "  ⏵⏵ bypass permissions on (shift+tab to cycle)";
        let coach = "  ⚠ bedrock-tools: Language coach: checking…";
        // Claude's own screen, of the terminal's size: the banner at the
        // top, its spinner, notes row and input row at the bottom.
        let screen = |lines: usize, spinner: &[&str], footer: &[&str]| {
            let mut bottom: Vec<&str> = spinner.to_vec();
            bottom.extend(["", RULE, "❯ ", RULE]);
            bottom.extend(footer);
            let gap = lines - banner.len() - bottom.len();
            let mut rows: Vec<&str> = banner.to_vec();
            rows.extend(std::iter::repeat_n("", gap));
            rows.extend(bottom);
            rows.join("\r\n")
        };
        let working = ["✻ Proofing…", "  ⎿  Tip: run /help"];
        let mut hidden = Vec::new();
        for (spinner, footer) in [
            (&working[..], &[coach, footer][..]),
            (&working[..], &[footer][..]),
            (&[""][..], &[footer][..]),
        ] {
            cx.update(|window, cx| {
                let _ = window.draw(cx);
            });
            let lines = terminal.read_with(&cx, |terminal, _| terminal.viewport_lines());
            let screen = screen(lines, spinner, footer);
            terminal.update(&mut cx, |terminal, cx| {
                terminal.write_output(b"\x1b[2J\x1b[H", cx);
                terminal.write_output(screen.as_bytes(), cx);
            });
            cx.run_until_parked();
            cx.executor().advance_clock(SCREEN_SETTLE * 2);
            cx.run_until_parked();
            hidden.push(view.read_with(&cx, |view, _| view.bottom_clip().hidden_rows));
        }
        assert_eq!(hidden, [6, 6, 6]);
    }

    /// The row less a tab takes for a moment to give its session its size
    /// again doesn't move a short conversation, which Claude draws at the
    /// top.
    #[gpui::test]
    async fn a_short_conversation_stays_while_the_box_gives_its_size(cx: &mut TestAppContext) {
        let (input, terminal, view, mut cx) = open_box(cx).await;
        let banner = [
            "",
            " ▐▛███▜▌   Claude Code v2.1.302",
            "▝▜█████▛▘  Opus 5.5 (1M context)",
            "  ▘▘ ▝▝    ~/ib-test",
            "",
            "> say only OK",
            "● OK",
        ];
        let bottom = [
            "",
            "",
            RULE,
            "❯ ",
            RULE,
            "  ⏵⏵ bypass permissions on (shift+tab to cycle)",
        ];
        let draw = |cx: &mut VisualTestContext| {
            cx.update(|window, cx| {
                let _ = window.draw(cx);
            });
            let lines = terminal.read_with(cx, |terminal, _| terminal.viewport_lines());
            let mut rows: Vec<&str> = banner.to_vec();
            rows.extend(std::iter::repeat_n("", lines - banner.len() - bottom.len()));
            rows.extend(bottom);
            terminal.update(cx, |terminal, cx| {
                terminal.write_output(b"\x1b[2J\x1b[H", cx);
                terminal.write_output(rows.join("\r\n").as_bytes(), cx);
            });
            cx.run_until_parked();
            cx.executor().advance_clock(SCREEN_SETTLE * 2);
            cx.run_until_parked();
        };
        draw(&mut cx);
        draw(&mut cx);
        let shown_above = |clip: BottomClip| clip.extra_rows - clip.hidden_rows;
        let before = view.read_with(&cx, |view, _| view.bottom_clip());
        assert!(before.extra_rows > 0);
        input.update(&mut cx, |input, cx| input.give_session_this_size(cx));
        let during = view.read_with(&cx, |view, _| view.bottom_clip());
        assert_eq!(during.extra_rows, before.extra_rows - 1);
        assert_eq!(shown_above(during), shown_above(before));
        cx.executor().advance_clock(SIZE_CLAIM_HOLD);
        cx.run_until_parked();
        draw(&mut cx);
        let after = view.read_with(&cx, |view, _| view.bottom_clip());
        assert_eq!(after, before);
    }

    #[gpui::test]
    async fn a_plugin_note_after_the_first_message_keeps_the_terminal_size(
        cx: &mut TestAppContext,
    ) {
        let (_input, terminal, view, mut cx) = open_box(cx).await;
        let footer = "  ⏵⏵ bypass permissions on (shift+tab to cycle)\n    opus-5-5[1m] · main";
        show(
            &format!("● Done.\n{RULE}\n❯ \n{RULE}\n{footer}\n"),
            &terminal,
            &mut cx,
        );
        let first = view.read_with(&cx, |view, _| view.bottom_clip());
        assert_eq!(
            first.extra_rows, 7,
            "two rows more than the input row takes"
        );
        show(
            &format!(
                "● Done.\n{RULE}\n❯ \n{RULE}\n  ⚠ bedrock-tools: Language coach: checking…\n{footer}\n"
            ),
            &terminal,
            &mut cx,
        );
        view.read_with(&cx, |view, _| {
            assert_eq!(
                view.bottom_clip(),
                BottomClip {
                    extra_rows: 7,
                    hidden_rows: 6
                }
            );
        });
    }

    #[gpui::test]
    async fn the_box_sends_and_hides_claudes_input_row(cx: &mut TestAppContext) {
        let (input, terminal, view, mut cx) = open_box(cx).await;
        show(
            &prompt("⏵⏵ bypass permissions on (shift+tab to cycle) · ← for agents"),
            &terminal,
            &mut cx,
        );
        // Spare rows, for footer rows that come later.
        view.read_with(&cx, |view, _| {
            assert_eq!(
                view.bottom_clip(),
                BottomClip {
                    extra_rows: 6,
                    hidden_rows: 4
                }
            );
        });
        sent(&terminal, &mut cx);

        cx.simulate_input("first");
        cx.simulate_keystrokes("shift-enter");
        cx.simulate_input("second");
        assert!(
            sent(&terminal, &mut cx).is_empty(),
            "typing stays in the box"
        );
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert_eq!(sent(&terminal, &mut cx), ["first\rsecond ", "\r"]);
        input.read_with(&cx, |input, cx| {
            assert!(input.message_editor.read(cx).is_empty(cx));
        });

        // Enter in the empty box is Claude's.
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert_eq!(sent(&terminal, &mut cx), ["\r"]);

        // Up brings back what was sent.
        cx.simulate_keystrokes("up");
        input.read_with(&cx, |input, cx| {
            assert_eq!(input.message_editor.read(cx).text(cx), "first\nsecond");
        });
        cx.simulate_keystrokes("down");
        input.read_with(&cx, |input, cx| {
            assert!(input.message_editor.read(cx).is_empty(cx));
        });

        // Shift+Tab is Claude's mode switch.
        cx.simulate_keystrokes("shift-tab");
        assert_eq!(sent(&terminal, &mut cx), ["\x1b[Z"]);
    }

    #[gpui::test]
    async fn a_message_waits_while_the_connection_is_away(cx: &mut TestAppContext) {
        let (input, terminal, _view, mut cx) = open_box(cx).await;
        let ready = prompt("⏵⏵ bypass permissions on (shift+tab to cycle) · ← for agents");
        show(&ready, &terminal, &mut cx);
        sent(&terminal, &mut cx);
        // The tab's `ssh` ended as its connection dropped: the screen is the
        // one from before, also Claude's input row.
        terminal.update(&mut cx, |terminal, cx| terminal.set_waits_to_respawn(true, cx));
        cx.run_until_parked();
        let note = |input: &Entity<ClaudeInput>, cx: &mut VisualTestContext| {
            cx.update(|window, cx| {
                input
                    .read(cx)
                    .note(window, cx)
                    .map(|note| note.text.to_string())
            })
        };
        assert_eq!(note(&input, &mut cx).as_deref(), Some("Reconnecting to the host…"));
        cx.simulate_input("hello");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        // Longer than a message waits for Claude's input row otherwise.
        for _ in 0..30 {
            cx.executor().advance_clock(Duration::from_secs(1));
            cx.run_until_parked();
        }
        assert!(sent(&terminal, &mut cx).is_empty(), "nothing goes to a terminal whose ssh ended");
        assert_eq!(
            note(&input, &mut cx).as_deref(),
            Some("Sends once the connection is back")
        );

        // The `ssh` started again and still connects: the screen with
        // Claude's input row is the one from before, and nothing goes,
        // however long it takes (25 s on 2026-11-22).
        terminal.update(&mut cx, |terminal, cx| terminal.set_waits_to_respawn(false, cx));
        cx.run_until_parked();
        for _ in 0..30 {
            cx.executor().advance_clock(Duration::from_secs(1));
            cx.run_until_parked();
        }
        assert!(
            sent(&terminal, &mut cx).is_empty(),
            "nothing goes to an ssh that has written nothing yet"
        );
        assert_eq!(
            note(&input, &mut cx).as_deref(),
            Some("Sends once the connection is back")
        );
        // Claude drew its screen: the message goes once that settled.
        show(&ready, &terminal, &mut cx);
        cx.executor().advance_clock(RESPAWN_SETTLE);
        cx.run_until_parked();
        cx.executor().advance_clock(Duration::from_millis(200));
        cx.run_until_parked();
        assert_eq!(sent(&terminal, &mut cx), ["hello ", "\r"]);
        input.read_with(&cx, |input, cx| {
            assert!(input.message_editor.read(cx).is_empty(cx));
        });
    }

    #[gpui::test]
    async fn escape_and_the_button_stop_claude_while_it_works(cx: &mut TestAppContext) {
        let (input, terminal, _view, mut cx) = open_box(cx).await;
        show(
            &prompt("⏵⏵ bypass permissions on (shift+tab to cycle) · ← for agents"),
            &terminal,
            &mut cx,
        );
        cx.simulate_keystrokes("escape");
        assert_eq!(
            sent(&terminal, &mut cx),
            ["\x1b"],
            "an idle Claude gets it, as typed there"
        );

        show(
            &format!(
                "✻ Flowing… (3s · thinking)\n{}",
                prompt("⏵⏵ bypass permissions on · esc to interrupt")
            ),
            &terminal,
            &mut cx,
        );
        input.read_with(&cx, |input, cx| assert!(input.working(cx)));
        cx.simulate_keystrokes("escape");
        assert_eq!(sent(&terminal, &mut cx), ["\x1b"]);

        // A message written while Claude works is queued with it, and
        // Claude lists it above its input row.
        cx.simulate_input("next");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert_eq!(sent(&terminal, &mut cx), ["next ", "\r"]);
        show(
            &format!(
                "✻ Flowing… (3s · thinking)\n❯ next\n  ⎿  Queued · ctrl+x ctrl+s to send now\n{}",
                prompt("⏵⏵ bypass permissions on · esc to interrupt")
            ),
            &terminal,
            &mut cx,
        );

        // Stopped, Claude puts queued messages back on lines of their own,
        // and the box takes them back.
        cx.simulate_input("more");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert_eq!(sent(&terminal, &mut cx), ["more ", "\r"]);
        cx.simulate_keystrokes("escape");
        assert_eq!(sent(&terminal, &mut cx), ["\x1b"]);
        show(
            &format!(
                "{RULE}\n❯ next\n  more\n{RULE}\n  ⏵⏵ bypass permissions on (shift+tab to cycle)\n"
            ),
            &terminal,
            &mut cx,
        );
        input.read_with(&cx, |input, cx| {
            assert_eq!(input.message_editor.read(cx).text(cx), "next\nmore")
        });
        assert_eq!(sent(&terminal, &mut cx).concat(), "\x15".repeat(6));
    }

    #[gpui::test]
    async fn escape_stops_claude_also_with_text_in_the_box(cx: &mut TestAppContext) {
        let (input, terminal, _view, mut cx) = open_box(cx).await;
        show(
            &format!(
                "✻ Flowing… (3s · thinking)\n{}",
                prompt("⏵⏵ bypass permissions on · esc to interrupt")
            ),
            &terminal,
            &mut cx,
        );
        cx.simulate_input("queued");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert_eq!(sent(&terminal, &mut cx), ["queued ", "\r"]);
        cx.simulate_input("half written");
        cx.run_until_parked();
        cx.simulate_keystrokes("escape");
        assert_eq!(sent(&terminal, &mut cx), ["\x1b"]);
        // Claude puts the queued message back into its input row, from where
        // it would go along with the next message.
        show(
            &format!(
                "{RULE}\n❯ queued\n{RULE}\n  ⏵⏵ bypass permissions on (shift+tab to cycle)\n"
            ),
            &terminal,
            &mut cx,
        );
        input.read_with(&cx, |input, cx| {
            assert_eq!(input.message_editor.read(cx).text(cx), "half written")
        });
        assert!(sent(&terminal, &mut cx).concat().starts_with("\x15"));
    }

    #[gpui::test]
    async fn text_typed_into_the_terminal_goes_into_the_box(cx: &mut TestAppContext) {
        let (input, terminal, view, mut cx) = open_box(cx).await;
        show(
            &prompt("⏵⏵ bypass permissions on (shift+tab to cycle)"),
            &terminal,
            &mut cx,
        );
        cx.simulate_input("draft ");
        cx.update(|window, cx| {
            view.read(cx).terminal_focus_handle().focus(window, cx);
        });
        cx.run_until_parked();
        cx.simulate_input("more");
        cx.run_until_parked();
        assert!(sent(&terminal, &mut cx).is_empty());
        input.read_with(&cx, |input, cx| {
            assert_eq!(input.message_editor.read(cx).text(cx), "draft more")
        });
        cx.update(|window, cx| {
            assert!(input.read(cx).message_editor.focus_handle(cx).is_focused(window));
            // Claude's input row stays under the box.
            assert!(!view.read(cx).shows_hidden_rows(window, cx));
        });

        // After Ctrl+G the keys are for Claude's own input row.
        cx.dispatch_action(ToggleInputFocus);
        cx.run_until_parked();
        cx.simulate_input("x");
        cx.run_until_parked();
        assert_eq!(sent(&terminal, &mut cx), ["x"]);
        cx.update(|window, cx| assert!(view.read(cx).shows_hidden_rows(window, cx)));
    }

    /// A click or a drag on the terminal while Claude's input row is under
    /// the box leaves the keys in the box, and Copy there copies what the
    /// drag selected. Before 2026-11-26 the click moved the keys to the
    /// terminal, and the usage record of the week before had the owner click
    /// back into the box after nearly every one of them.
    #[gpui::test]
    async fn a_click_on_the_terminal_leaves_the_keys_in_the_box(cx: &mut TestAppContext) {
        let (input, terminal, view, mut cx) = open_box(cx).await;
        show(
            &prompt("⏵⏵ bypass permissions on (shift+tab to cycle)"),
            &terminal,
            &mut cx,
        );
        cx.update(|window, cx| input.read(cx).message_editor.focus_handle(cx).focus(window, cx));
        cx.run_until_parked();
        cx.simulate_input("draft");
        cx.run_until_parked();
        usage::take();
        let names = |lines: &[serde_json::Value]| -> Vec<String> {
            lines
                .iter()
                .filter_map(|line| line["name"].as_str().map(str::to_string))
                .collect()
        };
        // "● Done." stands right above Claude's input row, which has a rule,
        // the row with "❯", a rule and the footer.
        let bounds = terminal.read_with(&cx, |terminal, _| terminal.last_content().terminal_bounds);
        let row = (bounds.num_lines() - 5) as f32 + 0.5;
        let at = |column: f32| {
            bounds.bounds.origin
                + gpui::point(bounds.cell_width * column, bounds.line_height * row)
        };
        let drag = |cx: &mut VisualTestContext| {
            cx.simulate_mouse_move(at(2.1), None, gpui::Modifiers::default());
            cx.simulate_mouse_down(at(2.1), gpui::MouseButton::Left, gpui::Modifiers::default());
            cx.simulate_mouse_move(
                at(6.1),
                Some(gpui::MouseButton::Left),
                gpui::Modifiers::default(),
            );
            cx.simulate_mouse_up(at(6.1), gpui::MouseButton::Left, gpui::Modifiers::default());
            cx.run_until_parked();
        };
        let copy = |cx: &mut VisualTestContext| {
            cx.update(|_, cx| cx.write_to_clipboard(ClipboardItem::new_string(String::new())));
            cx.dispatch_action(editor::actions::Copy);
            cx.update(|window, cx| terminal.update(cx, |terminal, cx| terminal.sync(window, cx)));
            cx.run_until_parked();
            cx.update(|_, cx| cx.read_from_clipboard().and_then(|item| item.text()))
        };

        // Claude Code, which takes the mouse, selects in its own view and
        // copies when the drag ends: Copy pressed after that, with nothing
        // selected in the box or in the terminal, leaves what Claude copied.
        // From 16:40 to the evening of 2026-11-26 the editor copied the
        // box's line then, and the owner pasted his draft, or nothing.
        cx.update(|_, cx| cx.write_to_clipboard(ClipboardItem::new_string("from Claude".into())));
        cx.dispatch_action(editor::actions::Copy);
        cx.run_until_parked();
        assert_eq!(
            cx.update(|_, cx| cx.read_from_clipboard().and_then(|item| item.text())),
            Some("from Claude".into())
        );
        assert_eq!(names(&usage::take()), ["copy-nothing-selected"]);

        drag(&mut cx);
        cx.update(|window, cx| {
            assert!(input.read(cx).message_editor.focus_handle(cx).is_focused(window));
            assert!(!view.read(cx).shows_hidden_rows(window, cx));
        });
        let lines = usage::take();
        assert_eq!(names(&lines), ["click-terminal"], "{lines:?}");
        assert_eq!(lines[0]["via"], "pointer");

        // Copy in the box copies what the drag selected in the terminal.
        assert_eq!(copy(&mut cx), Some("Done".into()));
        assert_eq!(names(&usage::take()), ["copy-terminal-selection"]);

        // What you type next goes on in the box.
        cx.simulate_input(" more");
        cx.run_until_parked();
        input.read_with(&cx, |input, cx| {
            assert_eq!(input.message_editor.read(cx).text(cx), "draft more")
        });
        assert!(sent(&terminal, &mut cx).is_empty());

        // With a selection in the box, Copy is the editor's.
        cx.dispatch_action(editor::actions::SelectAll);
        assert_eq!(copy(&mut cx), Some("draft more".into()));
        assert!(names(&usage::take()).is_empty());

        // After Ctrl+G the keys are for Claude's own input row, and a drag
        // there leaves them in the terminal.
        cx.dispatch_action(ToggleInputFocus);
        cx.run_until_parked();
        usage::take();
        drag(&mut cx);
        cx.update(|window, cx| {
            assert!(view.read(cx).terminal_is_focused(window));
            assert!(view.read(cx).shows_hidden_rows(window, cx));
        });
        assert!(names(&usage::take()).is_empty());
    }

    #[gpui::test]
    async fn a_message_claude_puts_back_after_an_escape_in_the_terminal_comes_back(
        cx: &mut TestAppContext,
    ) {
        let (input, terminal, view, mut cx) = open_box(cx).await;
        let idle = prompt("⏵⏵ bypass permissions on (shift+tab to cycle)");
        show(
            &format!(
                "✻ Flowing… (3s · thinking)\n{}",
                prompt("⏵⏵ bypass permissions on · esc to interrupt")
            ),
            &terminal,
            &mut cx,
        );
        cx.simulate_input("next");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert_eq!(sent(&terminal, &mut cx), ["next ", "\r"]);
        // An Escape in the terminal stops Claude, which draws its input row
        // empty, then puts the queued message back.
        cx.update(|window, cx| view.read(cx).terminal_focus_handle().focus(window, cx));
        cx.run_until_parked();
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        assert_eq!(sent(&terminal, &mut cx), ["\x1b"]);
        show(&idle, &terminal, &mut cx);
        show(
            &format!("{RULE}\n❯ next\n{RULE}\n  ⏵⏵ bypass permissions on (shift+tab to cycle)\n"),
            &terminal,
            &mut cx,
        );
        input.read_with(&cx, |input, cx| {
            assert_eq!(input.message_editor.read(cx).text(cx), "next")
        });
        assert!(sent(&terminal, &mut cx).concat().starts_with("\x15"));
    }

    #[gpui::test]
    async fn an_escape_in_the_terminal_right_after_a_send_counts_as_a_stop(
        cx: &mut TestAppContext,
    ) {
        let (input, terminal, view, mut cx) = open_box(cx).await;
        let idle = prompt("⏵⏵ bypass permissions on (shift+tab to cycle)");
        show(&idle, &terminal, &mut cx);
        cx.simulate_input("quick");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert_eq!(sent(&terminal, &mut cx), ["quick ", "\r"]);
        // Before Claude shows that it works.
        cx.update(|window, cx| view.read(cx).terminal_focus_handle().focus(window, cx));
        cx.run_until_parked();
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        assert_eq!(sent(&terminal, &mut cx), ["\x1b"]);
        // An Escape in the box then goes to Claude as typed there, which
        // opens no list for going back for one after the Escape that
        // stopped it (until 2026-11-21 the box dropped it for the rest of
        // the 3 s).
        cx.update(|window, cx| input.read(cx).message_editor.focus_handle(cx).focus(window, cx));
        cx.run_until_parked();
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        assert_eq!(sent(&terminal, &mut cx), ["\x1b"]);
        show(
            &format!("{RULE}\n❯ quick\n{RULE}\n  ⏵⏵ bypass permissions on (shift+tab to cycle)\n"),
            &terminal,
            &mut cx,
        );
        input.read_with(&cx, |input, cx| {
            assert_eq!(input.message_editor.read(cx).text(cx), "quick")
        });
    }

    #[gpui::test]
    async fn an_escape_in_the_terminal_stops_claude_also_at_its_menu(cx: &mut TestAppContext) {
        let (input, terminal, view, mut cx) = open_box(cx).await;
        // After Ctrl+G, "/he" typed into Claude's own input row opened its
        // menu while Claude works.
        show(
            &format!(
                "✻ Flowing… (3s · thinking)\n{RULE}\n❯ /he\n{RULE}\n  ⏵⏵ bypass permissions on · esc to interrupt\n"
            ),
            &terminal,
            &mut cx,
        );
        cx.update(|window, cx| view.read(cx).terminal_focus_handle().focus(window, cx));
        cx.run_until_parked();
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        assert_eq!(sent(&terminal, &mut cx), ["\x1b"]);
        // Counted as a stop: one too many only brings a waiting message back.
        input.update(&mut cx, |input, _| {
            assert!(input.interrupted_at.is_some());
            input.interrupted_at = None;
        });
        // At plain text there an Escape stops Claude all the same.
        show(
            &format!(
                "✻ Flowing… (3s · thinking)\n{RULE}\n❯ wait a moment\n{RULE}\n  ⏵⏵ bypass permissions on · esc to interrupt\n"
            ),
            &terminal,
            &mut cx,
        );
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        assert_eq!(sent(&terminal, &mut cx), ["\x1b"]);
        input.read_with(&cx, |input, _| assert!(input.interrupted_at.is_some()));
    }

    #[gpui::test]
    async fn a_message_put_back_on_the_same_screen_comes_back(cx: &mut TestAppContext) {
        let (input, terminal, view, mut cx) = open_box(cx).await;
        show(
            &prompt("⏵⏵ bypass permissions on (shift+tab to cycle)"),
            &terminal,
            &mut cx,
        );
        cx.simulate_input("same");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert_eq!(sent(&terminal, &mut cx), ["same ", "\r"]);
        // Over SSH the screen with the message on its way can be the last one
        // before the stop, and the put-back one looks the same.
        let held = format!("{RULE}\n❯ same\n{RULE}\n  ⏵⏵ bypass permissions on (shift+tab to cycle)\n");
        show(&held, &terminal, &mut cx);
        cx.update(|window, cx| view.read(cx).terminal_focus_handle().focus(window, cx));
        cx.run_until_parked();
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        assert_eq!(sent(&terminal, &mut cx), ["\x1b"]);
        show(&held, &terminal, &mut cx);
        input.read_with(&cx, |input, cx| {
            assert_eq!(input.message_editor.read(cx).text(cx), "same")
        });
        assert!(sent(&terminal, &mut cx).concat().starts_with("\x15"));
    }

    #[gpui::test]
    async fn escape_with_text_leaves_a_question_that_just_came(cx: &mut TestAppContext) {
        let (input, terminal, _view, mut cx) = open_box(cx).await;
        show(
            &format!(
                "✻ Flowing… (3s · thinking)\n{}",
                prompt("⏵⏵ bypass permissions on · esc to interrupt")
            ),
            &terminal,
            &mut cx,
        );
        cx.simulate_input("next one");
        cx.run_until_parked();
        // Drawn this moment, before the box settled on it.
        terminal.update(&mut cx, |terminal, cx| {
            terminal.write_output(b"\x1b[2J\x1b[H", cx);
            terminal.write_output("\n".repeat(60).as_bytes(), cx);
            terminal.write_output(
                "Do you want to create note.txt?\n❯ 1. Yes\n  2. No\n\nEsc to cancel".as_bytes(),
                cx,
            );
        });
        cx.simulate_keystrokes("escape");
        assert!(sent(&terminal, &mut cx).is_empty());
        input.read_with(&cx, |input, cx| {
            assert_eq!(input.message_editor.read(cx).text(cx), "next one")
        });
    }

    #[gpui::test]
    async fn an_escape_in_the_terminal_brings_a_waiting_command_back(cx: &mut TestAppContext) {
        let (input, terminal, view, mut cx) = open_box(cx).await;
        let working = format!(
            "✻ Flowing… (3s · thinking)\n{}",
            prompt("⏵⏵ bypass permissions on · esc to interrupt")
        );
        show(&working, &terminal, &mut cx);
        cx.simulate_input("first");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert_eq!(sent(&terminal, &mut cx), ["first ", "\r"]);
        // A command waits until Claude is done.
        cx.simulate_input("/compact");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert!(sent(&terminal, &mut cx).is_empty());
        // An Escape in the terminal stops Claude, which puts "first" back;
        // the command comes back into the box, as after an Escape there.
        cx.update(|window, cx| view.read(cx).terminal_focus_handle().focus(window, cx));
        cx.run_until_parked();
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        assert_eq!(sent(&terminal, &mut cx), ["\x1b"]);
        show(
            &format!("{RULE}\n❯ first\n{RULE}\n  ⏵⏵ bypass permissions on (shift+tab to cycle)\n"),
            &terminal,
            &mut cx,
        );
        for _ in 0..40 {
            cx.executor().advance_clock(Duration::from_millis(100));
            cx.run_until_parked();
        }
        let keys = sent(&terminal, &mut cx).concat();
        assert!(
            !keys.is_empty() && keys.chars().all(|key| key == '\x15'),
            "only the put-back message is cleared: {keys:?}"
        );
        input.read_with(&cx, |input, cx| {
            assert_eq!(input.message_editor.read(cx).text(cx), "/compact")
        });
    }

    #[gpui::test]
    async fn text_typed_into_a_previews_terminal_goes_into_the_box(cx: &mut TestAppContext) {
        let (input, terminal, view, mut cx) = open_tab(true, cx).await;
        let preview =
            format!("● Done.\n{RULE}\n❯ \n{RULE}\n  Claude starts when you send a message\n");
        show(&preview, &terminal, &mut cx);
        cx.update(|window, cx| view.read(cx).terminal_focus_handle().focus(window, cx));
        cx.run_until_parked();
        cx.simulate_input("hello");
        cx.run_until_parked();
        assert!(sent(&terminal, &mut cx).is_empty());
        input.read_with(&cx, |input, cx| {
            assert_eq!(input.message_editor.read(cx).text(cx), "hello")
        });
    }

    #[gpui::test]
    async fn a_question_that_just_came_gets_what_you_type_in_the_terminal(
        cx: &mut TestAppContext,
    ) {
        let (input, terminal, view, mut cx) = open_box(cx).await;
        show(
            &prompt("⏵⏵ bypass permissions on (shift+tab to cycle)"),
            &terminal,
            &mut cx,
        );
        cx.update(|window, cx| view.read(cx).terminal_focus_handle().focus(window, cx));
        cx.run_until_parked();
        // Drawn this moment, before the box settled on it.
        terminal.update(&mut cx, |terminal, cx| {
            terminal.write_output(b"\x1b[2J\x1b[H", cx);
            terminal.write_output("\n".repeat(60).as_bytes(), cx);
            terminal.write_output(
                "Pick a color\n❯ 1. red\n  2. blue\n\nEnter to confirm · Esc to cancel".as_bytes(),
                cx,
            );
        });
        cx.simulate_input("2");
        assert_eq!(sent(&terminal, &mut cx), ["2"]);
        input.read_with(&cx, |input, cx| assert!(input.message_editor.read(cx).is_empty(cx)));
    }

    #[gpui::test]
    async fn text_typed_into_the_terminal_while_a_message_waits_for_its_image_is_held(
        cx: &mut TestAppContext,
    ) {
        let (input, terminal, view, mut cx) = open_box(cx).await;
        show(
            &prompt("⏵⏵ bypass permissions on (shift+tab to cycle)"),
            &terminal,
            &mut cx,
        );
        // As while a message waits for an image pasted right before Enter:
        // the box still holds it.
        cx.simulate_input("first");
        input.update(&mut cx, |input, _| {
            input.sending = Some(Task::ready(()));
            input.held_keys = Some(String::new());
        });
        cx.update(|window, cx| view.read(cx).terminal_focus_handle().focus(window, cx));
        cx.run_until_parked();
        cx.simulate_input("next");
        cx.run_until_parked();
        assert!(sent(&terminal, &mut cx).is_empty());
        input.read_with(&cx, |input, _| assert_eq!(input.held_keys.as_deref(), Some("next")));
        // A paste of lines into the terminal keeps them.
        cx.update(|window, cx| view.read(cx).terminal_focus_handle().focus(window, cx));
        cx.write_to_clipboard(gpui::ClipboardItem::new_string("a\nb".into()));
        cx.dispatch_action(terminal::Paste);
        cx.run_until_parked();
        input.read_with(&cx, |input, _| {
            assert_eq!(input.held_keys.as_deref(), Some("nexta\nb"))
        });
        // Backspace and a paste in the box are for the held keys too, and
        // they go with the draft.
        cx.simulate_keystrokes("backspace");
        cx.write_to_clipboard(gpui::ClipboardItem::new_string("c".into()));
        cx.dispatch_action(editor::actions::Paste);
        cx.run_until_parked();
        input.read_with(&cx, |input, cx| {
            assert_eq!(input.held_keys.as_deref(), Some("nexta\nc"));
            assert_eq!(input.message_editor.read(cx).text(cx), "first");
            assert!(input.draft_payload(cx).is_some_and(|draft| draft.contains("nexta\\nc")));
            assert!(input.holds_text(cx));
        });
        // Other edits don't reach the message, and a new line goes to the
        // held keys.
        cx.simulate_keystrokes("ctrl-z alt-backspace tab shift-enter");
        cx.run_until_parked();
        // A command of the window goes on, such as Ctrl+G to the terminal.
        cx.simulate_keystrokes("ctrl-g");
        cx.run_until_parked();
        cx.update(|window, cx| {
            assert!(view.read(cx).terminal_is_focused(window));
            input.read(cx).message_editor.focus_handle(cx).focus(window, cx);
        });
        cx.run_until_parked();
        input.read_with(&cx, |input, cx| {
            assert_eq!(input.held_keys.as_deref(), Some("nexta\nc\n"));
            assert_eq!(input.message_editor.read(cx).text(cx), "first");
        });
        // An Escape brings the message back, and the held keys follow on a
        // line of their own.
        cx.simulate_input("d");
        input.update_in(&mut cx, |input, window, cx| input.cancel_send(window, cx));
        cx.run_until_parked();
        input.read_with(&cx, |input, cx| {
            assert_eq!(input.message_editor.read(cx).text(cx), "first\nnexta\nc\nd")
        });
    }

    #[gpui::test]
    async fn a_message_put_back_after_a_stop_does_not_go_again(cx: &mut TestAppContext) {
        let (input, terminal, view, mut cx) = open_box(cx).await;
        let idle = prompt("⏵⏵ bypass permissions on (shift+tab to cycle)");
        show(&idle, &terminal, &mut cx);
        cx.simulate_input("say only ONE");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert_eq!(sent(&terminal, &mut cx), ["say only ONE ", "\r"]);
        // Claude works on it, then an Escape in the terminal stops it and
        // Claude puts the message back, which comes back into the box.
        show(
            &format!(
                "✻ Flowing… (1s)\n{}",
                prompt("⏵⏵ bypass permissions on · esc to interrupt")
            ),
            &terminal,
            &mut cx,
        );
        cx.update(|window, cx| view.read(cx).terminal_focus_handle().focus(window, cx));
        cx.run_until_parked();
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        assert_eq!(sent(&terminal, &mut cx), ["\x1b"]);
        let put_back = format!(
            "{RULE}\n❯ say only ONE\n{RULE}\n  ⏵⏵ bypass permissions on (shift+tab to cycle)\n"
        );
        show(&put_back, &terminal, &mut cx);
        cx.executor().advance_clock(Duration::from_secs(3));
        cx.run_until_parked();
        let cleared = sent(&terminal, &mut cx);
        assert!(
            cleared.iter().all(|keys| keys.chars().all(|key| key == '\x15')),
            "no second Enter: {cleared:?}"
        );
        input.read_with(&cx, |input, cx| {
            assert_eq!(input.message_editor.read(cx).text(cx), "say only ONE")
        });
        show(&idle, &terminal, &mut cx);

        // What you type takes its place.
        cx.simulate_input("say only TWO");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert_eq!(sent(&terminal, &mut cx), ["say only TWO ", "\r"]);

        // An Escape right after a send stops Claude before it shows that it
        // works.
        show(&took("say only TWO"), &terminal, &mut cx);
        cx.executor().advance_clock(Duration::from_secs(3));
        cx.run_until_parked();
        sent(&terminal, &mut cx);
        cx.simulate_input("say only THREE");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert_eq!(sent(&terminal, &mut cx), ["say only THREE ", "\r"]);
        cx.simulate_keystrokes("escape");
        assert_eq!(sent(&terminal, &mut cx), ["\x1b"]);
    }

    /// Claude's list for going back and the question after it, as Claude
    /// Code 2.1.330 drew them in a terminal of 110 columns on 2026-11-21.
    fn rewind_screens() -> (String, String) {
        let border = "▔".repeat(110);
        let list = format!(
            "● TWO\n\n{border}\n  Rewind\n\n  Restore the code and/or conversation to the point before…\n\n    say only ONE\n    No code changes\n\n  ❯ say only TWO\n    No code changes\n\n    (current)\n\n\n\n  Enter to continue · Esc to cancel\n"
        );
        let confirm = format!(
            "● TWO\n\n{border}\n  Rewind\n\n  Restore to the point before you sent this message:\n\n  │ say only TWO\n  │ (9s ago)\n\n  The conversation goes back to before this message.\n  The code will be unchanged.\n\n  ❯ 1. Restore conversation\n    2. Summarize from here\n    3. Summarize up to here\n    4. Never mind\n"
        );
        (list, confirm)
    }

    #[test]
    fn the_list_for_going_back_is_told_by_its_title() {
        let rows = |screen: &str| screen.lines().map(str::to_string).collect::<Vec<_>>();
        let (list, confirm) = rewind_screens();
        assert!(shows_rewind(&rows(&list)));
        assert!(shows_rewind(&rows(&confirm)));
        assert_eq!(read_screen(&rows(&list)), Screen::Question);
        // Another panel under such a border.
        let border = "▔".repeat(110);
        let model = format!(
            "{border}\n  Select model\n\n  ❯ 1. Default\n    2. Rewind\n\n  Enter to confirm · Esc to cancel\n"
        );
        assert!(!shows_rewind(&rows(&model)));
        // A reply that has the word on a row of its own, above Claude's
        // input row.
        let reply = format!(
            "● Press Escape twice:\n  Rewind\n{}",
            prompt("⏵⏵ bypass permissions on (shift+tab to cycle)")
        );
        assert!(!shows_rewind(&rows(&reply)));
    }

    #[gpui::test]
    async fn escapes_at_an_idle_claude_go_to_it(cx: &mut TestAppContext) {
        let (input, terminal, _view, mut cx) = open_box(cx).await;
        let idle = prompt("⏵⏵ bypass permissions on (shift+tab to cycle)");
        show(&idle, &terminal, &mut cx);
        // Two of them open Claude's list for going back.
        cx.simulate_keystrokes("escape");
        assert_eq!(sent(&terminal, &mut cx), ["\x1b"]);
        cx.simulate_keystrokes("escape");
        assert_eq!(sent(&terminal, &mut cx), ["\x1b"]);
        // With text in the box they are the box's own, see
        // `two_escapes_clear_the_text_of_the_box`.
        cx.simulate_input("half a message");
        cx.simulate_keystrokes("escape");
        assert!(sent(&terminal, &mut cx).is_empty());
        input.update_in(&mut cx, |input, window, cx| {
            input
                .message_editor
                .update(cx, |editor, cx| editor.clear(window, cx))
        });
        cx.run_until_parked();
        cx.simulate_keystrokes("escape");
        assert_eq!(sent(&terminal, &mut cx), ["\x1b"]);
        // Also with text in Claude's input row, which two clear there, as
        // the box's bottom row tells of it and nothing else gets it out.
        show(
            &format!("{RULE}\n❯ typed there\n{RULE}\n  ⏵⏵ bypass permissions on (shift+tab to cycle)\n"),
            &terminal,
            &mut cx,
        );
        cx.simulate_keystrokes("escape escape");
        assert_eq!(sent(&terminal, &mut cx), ["\x1b", "\x1b"]);
        // And after the one Escape that goes right after a send, which
        // stops Claude before it shows that it works.
        show(&idle, &terminal, &mut cx);
        cx.simulate_input("say only ONE");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert_eq!(sent(&terminal, &mut cx), ["say only ONE ", "\r"]);
        cx.simulate_keystrokes("escape escape");
        assert_eq!(sent(&terminal, &mut cx), ["\x1b", "\x1b"]);
    }

    #[gpui::test]
    async fn two_escapes_clear_the_text_of_the_box(cx: &mut TestAppContext) {
        let (input, terminal, _view, mut cx) = open_box(cx).await;
        let text = |input: &Entity<ClaudeInput>, cx: &VisualTestContext| {
            input.read_with(cx, |input, cx| input.message_editor.read(cx).text(cx))
        };
        show(
            &prompt("⏵⏵ bypass permissions on (shift+tab to cycle)"),
            &terminal,
            &mut cx,
        );
        cx.simulate_input("half a message");
        // The first one says what a second does, as Claude's input row.
        cx.simulate_keystrokes("escape");
        input.read_with(&cx, |input, _| {
            assert_eq!(input.flash.as_deref(), Some("Esc again to clear"))
        });
        assert_eq!(text(&input, &cx), "half a message");
        cx.executor().advance_clock(Duration::from_millis(300));
        cx.simulate_keystrokes("escape");
        assert_eq!(text(&input, &cx), "");
        // The bottom row says how the text comes back.
        input.read_with(&cx, |input, _| {
            assert!(
                input.flash.as_ref().is_some_and(|flash| {
                    flash.starts_with("Cleared: ") && flash.ends_with(" brings it back")
                }),
                "{:?}",
                input.flash
            )
        });
        // Claude got none of them, as two would open its list for going
        // back.
        assert!(sent(&terminal, &mut cx).is_empty());
        // Undo brings the text back.
        cx.dispatch_action(editor::actions::Undo);
        cx.run_until_parked();
        assert_eq!(text(&input, &cx), "half a message");
        // A second one later than Claude's own second counts as a first.
        cx.simulate_keystrokes("escape");
        cx.executor().advance_clock(Duration::from_millis(1500));
        cx.run_until_parked();
        input.read_with(&cx, |input, _| assert_eq!(input.flash, None));
        cx.simulate_keystrokes("escape");
        assert_eq!(text(&input, &cx), "half a message");
        cx.executor().advance_clock(Duration::from_millis(300));
        cx.simulate_keystrokes("escape");
        assert_eq!(text(&input, &cx), "");
        assert!(sent(&terminal, &mut cx).is_empty());
        // The empty box's Escapes are Claude's again.
        cx.simulate_keystrokes("escape escape");
        assert_eq!(sent(&terminal, &mut cx), ["\x1b", "\x1b"]);
    }

    #[gpui::test]
    async fn ctrl_c_in_the_box_stops_claude_or_clears_the_box(cx: &mut TestAppContext) {
        let (input, terminal, _view, mut cx) = open_box(cx).await;
        let text = |input: &Entity<ClaudeInput>, cx: &VisualTestContext| {
            input.read_with(cx, |input, cx| input.message_editor.read(cx).text(cx))
        };
        let working = format!(
            "✻ Flowing… (3s · thinking)\n{}",
            prompt("⏵⏵ bypass permissions on · esc to interrupt")
        );
        // While Claude works it stops it, as Escape, and text stays.
        show(&working, &terminal, &mut cx);
        cx.dispatch_action(Interrupt);
        assert_eq!(sent(&terminal, &mut cx), ["\x1b"]);
        cx.simulate_input("next one");
        cx.dispatch_action(Interrupt);
        assert_eq!(sent(&terminal, &mut cx), ["\x1b"]);
        assert_eq!(text(&input, &cx), "next one");
        // While Claude is idle it clears the box at once; Undo brings the
        // text back.
        show(
            &prompt("⏵⏵ bypass permissions on (shift+tab to cycle)"),
            &terminal,
            &mut cx,
        );
        cx.executor().advance_clock(STOP_REPEATS);
        cx.dispatch_action(Interrupt);
        assert_eq!(text(&input, &cx), "");
        assert!(sent(&terminal, &mut cx).is_empty());
        cx.dispatch_action(editor::actions::Undo);
        cx.run_until_parked();
        assert_eq!(text(&input, &cx), "next one");
        cx.dispatch_action(Interrupt);
        // With nothing to clear it would be the first of the two that
        // leave Claude: none goes, and the box says so.
        cx.dispatch_action(Interrupt);
        cx.dispatch_action(Interrupt);
        assert!(sent(&terminal, &mut cx).is_empty());
        input.read_with(&cx, |input, _| {
            assert_eq!(
                input.flash.as_deref(),
                Some("Ctrl+C not sent: Claude is idle, and two would exit it")
            )
        });
        // A panel or a question closes, as with Escape.
        show(
            "Do you want to create note.txt?\n❯ 1. Yes\n  2. No\n\nEsc to cancel",
            &terminal,
            &mut cx,
        );
        cx.update(|window, cx| input.read(cx).message_editor.focus_handle(cx).focus(window, cx));
        cx.run_until_parked();
        cx.dispatch_action(Interrupt);
        assert_eq!(sent(&terminal, &mut cx), ["\x1b"]);
        // In the half second after that, with Claude's input row back
        // already, a second one is for what closed too: text typed
        // meanwhile stays.
        cx.simulate_input("draft");
        terminal.update(&mut cx, |terminal, cx| {
            terminal.write_output(b"\x1b[2J\x1b[H", cx);
            terminal.write_output("\n".repeat(60).as_bytes(), cx);
            terminal.write_output(
                prompt("⏵⏵ bypass permissions on (shift+tab to cycle)")
                    .trim_end()
                    .as_bytes(),
                cx,
            );
        });
        cx.run_until_parked();
        cx.dispatch_action(Interrupt);
        assert_eq!(text(&input, &cx), "draft");
        assert!(sent(&terminal, &mut cx).is_empty());
        input.read_with(&cx, |input, _| {
            assert!(
                input
                    .flash
                    .as_ref()
                    .is_some_and(|flash| flash.starts_with("Closed what Claude showed")),
                "{:?}",
                input.flash
            )
        });
    }

    #[gpui::test]
    async fn claudes_own_keys_go_to_claude(cx: &mut TestAppContext) {
        let (input, terminal, view, mut cx) = open_box(cx).await;
        show(
            &prompt("⏵⏵ bypass permissions on (shift+tab to cycle)"),
            &terminal,
            &mut cx,
        );
        cx.dispatch_action(ShowTranscript);
        assert_eq!(sent(&terminal, &mut cx), ["\x0f"]);
        cx.dispatch_action(ToggleTasks);
        assert_eq!(sent(&terminal, &mut cx), ["\x14"]);
        cx.dispatch_action(RedrawScreen);
        assert_eq!(sent(&terminal, &mut cx), ["\x0c"]);
        cx.dispatch_action(StopBackgroundAgents);
        assert_eq!(sent(&terminal, &mut cx).concat(), "\x18\x0b");
        cx.dispatch_action(ToggleThinking);
        assert_eq!(sent(&terminal, &mut cx), ["\x1bt"]);
        cx.dispatch_action(SearchHistory);
        assert_eq!(sent(&terminal, &mut cx), ["\x12"]);
        // By their keys, where the platform's keymap has them.
        cx.simulate_keystrokes("alt-p");
        assert_eq!(sent(&terminal, &mut cx), ["\x1bp"]);
        cx.simulate_keystrokes("alt-o");
        assert_eq!(sent(&terminal, &mut cx), ["\x1bo"]);
        // Down at an empty box is Claude's, for its background tasks; Left
        // stays the editor's, as Claude's view of its sessions takes the
        // tab from its session.
        cx.simulate_keystrokes("down");
        assert_eq!(sent(&terminal, &mut cx), ["\x1b[B"]);
        cx.simulate_keystrokes("left");
        assert!(sent(&terminal, &mut cx).is_empty());
        // With text in the box the arrows are the editor's, the search
        // says why it doesn't open, and the others go all the same.
        cx.simulate_input("half a message");
        cx.simulate_keystrokes("left down");
        cx.dispatch_action(SearchHistory);
        assert!(sent(&terminal, &mut cx).is_empty());
        input.read_with(&cx, |input, _| {
            assert_eq!(
                input.flash.as_deref(),
                Some("Ctrl+R searches Claude's history from an empty box")
            )
        });
        cx.dispatch_action(ShowTranscript);
        assert_eq!(sent(&terminal, &mut cx), ["\x0f"]);
        input.read_with(&cx, |input, _| assert_eq!(input.flash, None));
        // What Claude shows for the key takes the keys, also with the text
        // in the box, which stays.
        show(
            &format!("{RULE}\n  Showing detailed transcript · ctrl+o to toggle · ↑/↓ to scroll\n"),
            &terminal,
            &mut cx,
        );
        cx.update(|window, cx| {
            assert!(view.read(cx).terminal_is_focused(window));
            // The bottom row says how to get out of it.
            assert_eq!(
                input.read(cx).note_text(window, cx).as_deref(),
                Some("Claude's transcript: Escape closes it")
            );
        });
        input.read_with(&cx, |input, cx| {
            assert_eq!(input.message_editor.read(cx).text(cx), "half a message")
        });
        // And the box has them back when Claude's input row shows again.
        show(
            &prompt("⏵⏵ bypass permissions on (shift+tab to cycle)"),
            &terminal,
            &mut cx,
        );
        cx.update(|window, cx| {
            assert!(!view.read(cx).terminal_is_focused(window));
        });
    }

    /// Text you wrote is never cleared by the keys you pressed to stop
    /// Claude. On 2026-11-21, for some hours, the box did as Claude Code
    /// does: three or four Escapes, or two Ctrl+C, while Claude worked
    /// stopped it and cleared the draft, and in the 3 s after a send an
    /// Escape with new text in the box was the first of the two that clear
    /// that text (the review of that day).
    #[gpui::test]
    async fn the_keys_that_stop_claude_leave_the_text_of_the_box(cx: &mut TestAppContext) {
        let (input, terminal, _view, mut cx) = open_box(cx).await;
        let text = |input: &Entity<ClaudeInput>, cx: &VisualTestContext| {
            input.read_with(cx, |input, cx| input.message_editor.read(cx).text(cx))
        };
        let idle = prompt("⏵⏵ bypass permissions on (shift+tab to cycle)");
        let working = format!(
            "✻ Flowing… (3s · thinking)\n{}",
            prompt("⏵⏵ bypass permissions on · esc to interrupt")
        );
        let pass = |cx: &mut VisualTestContext, millis: u64| {
            cx.executor().advance_clock(Duration::from_millis(millis));
            cx.run_until_parked();
        };
        for stop_with_escape in [true, false] {
            let press = |cx: &mut VisualTestContext| {
                if stop_with_escape {
                    cx.simulate_keystrokes("escape");
                } else {
                    cx.dispatch_action(Interrupt);
                }
            };
            // Four of them in a row, as the owner presses Escape; Claude
            // stops on the first and shows it before the third.
            show(&working, &terminal, &mut cx);
            cx.simulate_input("my next draft");
            press(&mut cx);
            assert_eq!(sent(&terminal, &mut cx), ["\x1b"]);
            pass(&mut cx, 150);
            press(&mut cx);
            sent(&terminal, &mut cx);
            terminal.update(&mut cx, |terminal, cx| {
                terminal.write_output(b"\x1b[2J\x1b[H", cx);
                terminal.write_output("\n".repeat(60).as_bytes(), cx);
                terminal.write_output(idle.trim_end().as_bytes(), cx);
            });
            pass(&mut cx, 150);
            press(&mut cx);
            pass(&mut cx, 150);
            press(&mut cx);
            assert_eq!(text(&input, &cx), "my next draft");
            assert!(sent(&terminal, &mut cx).is_empty());
            // The bottom row says why the text is still there.
            input.read_with(&cx, |input, _| {
                assert_eq!(
                    input.flash.as_deref(),
                    Some(if stop_with_escape {
                        "Claude stopped: Escape again in a moment clears the text"
                    } else {
                        "Claude stopped: Ctrl+C again in a moment clears the text"
                    })
                )
            });
            // A slower one is still one of the run, which ends a second
            // after its last key.
            pass(&mut cx, 900);
            press(&mut cx);
            assert_eq!(text(&input, &cx), "my next draft");
            // A second later the keys are for the text again.
            pass(&mut cx, 1000);
            press(&mut cx);
            if stop_with_escape {
                assert_eq!(text(&input, &cx), "my next draft");
                pass(&mut cx, 300);
                press(&mut cx);
            }
            assert_eq!(text(&input, &cx), "");
            pass(&mut cx, 4000);

            // In the 3 s after a send, with text typed since: the first
            // one stops Claude, and the text stays through the next ones.
            show(&idle, &terminal, &mut cx);
            cx.simulate_input("say only ONE");
            cx.simulate_keystrokes("enter");
            cx.run_until_parked();
            assert_eq!(sent(&terminal, &mut cx), ["say only ONE ", "\r"]);
            cx.simulate_input("oops");
            press(&mut cx);
            assert_eq!(sent(&terminal, &mut cx), ["\x1b"]);
            pass(&mut cx, 200);
            press(&mut cx);
            assert_eq!(text(&input, &cx), "oops");
            assert!(sent(&terminal, &mut cx).is_empty());
            input.update_in(&mut cx, |input, window, cx| {
                input
                    .message_editor
                    .update(cx, |editor, cx| editor.clear(window, cx))
            });
            pass(&mut cx, 4000);
        }
    }

    #[gpui::test]
    async fn the_clearing_keys_leave_the_box_alone_while_an_input_method_composes(
        cx: &mut TestAppContext,
    ) {
        use gpui::EntityInputHandler as _;
        let (input, terminal, _view, mut cx) = open_box(cx).await;
        let text = |input: &Entity<ClaudeInput>, cx: &VisualTestContext| {
            input.read_with(cx, |input, cx| input.message_editor.read(cx).text(cx))
        };
        show(
            &prompt("⏵⏵ bypass permissions on (shift+tab to cycle)"),
            &terminal,
            &mut cx,
        );
        cx.simulate_input("你好 ");
        let editor = input.read_with(&cx, |input, cx| input.message_editor.read(cx).editor().clone());
        editor.update_in(&mut cx, |editor, window, cx| {
            editor.replace_and_mark_text_in_range(None, "zhong", None, window, cx)
        });
        cx.run_until_parked();
        cx.dispatch_action(Interrupt);
        cx.dispatch_action(editor::actions::DeleteToBeginningOfLine::default());
        input.update_in(&mut cx, |input, window, cx| {
            input.escape_with_text(window, cx);
            input.escape_with_text(window, cx);
        });
        cx.run_until_parked();
        assert_eq!(text(&input, &cx), "你好 zhong");
        assert!(sent(&terminal, &mut cx).is_empty());
        // The word is chosen: the keys are for the text again.
        editor.update_in(&mut cx, |editor, window, cx| {
            editor.replace_text_in_range(None, "中", window, cx)
        });
        cx.run_until_parked();
        assert_eq!(text(&input, &cx), "你好 中");
        cx.dispatch_action(Interrupt);
        assert_eq!(text(&input, &cx), "");
    }

    /// In the 3 s after a send, a key with text in the box stops the
    /// message on its way; once its turn is over, or after a command, the
    /// key is for the text. On 2026-11-21 the 3 s counted whatever Claude
    /// did: after a reply within them, three Escapes pressed to clear
    /// "oops" did nothing and said nothing (the second review of that
    /// day).
    #[gpui::test]
    async fn after_a_turn_that_is_over_the_keys_are_for_the_text(cx: &mut TestAppContext) {
        let (input, terminal, _view, mut cx) = open_box(cx).await;
        let text = |input: &Entity<ClaudeInput>, cx: &VisualTestContext| {
            input.read_with(cx, |input, cx| input.message_editor.read(cx).text(cx))
        };
        let flash = |input: &Entity<ClaudeInput>, cx: &VisualTestContext| {
            input.read_with(cx, |input, _| input.flash.as_ref().map(|flash| flash.to_string()))
        };
        let idle = prompt("⏵⏵ bypass permissions on (shift+tab to cycle)");
        let working = format!(
            "✻ Flowing… (1s)\n{}",
            prompt("⏵⏵ bypass permissions on · esc to interrupt")
        );
        for clear_with_escape in [true, false] {
            // The reply came within the 3 s: Claude worked and is idle.
            show(&idle, &terminal, &mut cx);
            cx.simulate_input("say only ONE");
            cx.simulate_keystrokes("enter");
            cx.run_until_parked();
            show(&working, &terminal, &mut cx);
            show(&took("say only ONE"), &terminal, &mut cx);
            sent(&terminal, &mut cx);
            cx.simulate_input("oops");
            if clear_with_escape {
                cx.simulate_keystrokes("escape");
                assert_eq!(flash(&input, &cx).as_deref(), Some("Esc again to clear"));
                cx.executor().advance_clock(Duration::from_millis(300));
                cx.simulate_keystrokes("escape");
            } else {
                cx.dispatch_action(Interrupt);
            }
            assert_eq!(text(&input, &cx), "");
            assert!(sent(&terminal, &mut cx).is_empty());
            cx.executor().advance_clock(Duration::from_secs(16));
            cx.run_until_parked();
        }
    }

    /// An Escape of the box closes what the box settled on as a question
    /// or a panel, and a screen it can't read only once that showed for a
    /// second. On 2026-11-21 a Ctrl+C that met such a screen for a moment
    /// went to Claude as the Escape that closes a panel, and the bottom
    /// row said that it closed what Claude showed (the second review of
    /// that day).
    #[gpui::test]
    async fn an_escape_closes_no_screen_that_came_this_moment(cx: &mut TestAppContext) {
        let (input, terminal, view, mut cx) = open_box(cx).await;
        let flash = |input: &Entity<ClaudeInput>, cx: &VisualTestContext| {
            input.read_with(cx, |input, _| input.flash.as_ref().map(|flash| flash.to_string()))
        };
        show(
            &prompt("⏵⏵ bypass permissions on (shift+tab to cycle)"),
            &terminal,
            &mut cx,
        );
        // Typed a moment ago, so the keys stay in the box.
        cx.simulate_input("x");
        cx.simulate_keystrokes("backspace");
        show("● Reading the conversation\n  one moment", &terminal, &mut cx);
        cx.update(|window, cx| assert!(!view.read(cx).terminal_is_focused(window)));
        sent(&terminal, &mut cx);
        for interrupt in [false, true] {
            if interrupt {
                cx.dispatch_action(Interrupt);
            } else {
                cx.simulate_keystrokes("escape");
            }
            assert!(sent(&terminal, &mut cx).is_empty());
            assert_eq!(
                flash(&input, &cx).as_deref(),
                Some("Claude's screen changes this moment: Escape again once it shows")
            );
        }
        // It stays: Claude shows something, and Escape closes it, from a
        // box you came back to.
        cx.executor().advance_clock(UNREAD_SETTLE);
        cx.run_until_parked();
        cx.update(|window, cx| input.read(cx).message_editor.focus_handle(cx).focus(window, cx));
        cx.run_until_parked();
        sent(&terminal, &mut cx);
        cx.simulate_keystrokes("escape");
        assert_eq!(sent(&terminal, &mut cx), ["\x1b"]);
        cx.simulate_keystrokes("escape");
        assert!(sent(&terminal, &mut cx).is_empty());
        assert!(flash(&input, &cx).is_some_and(|flash| flash.starts_with("Closed what Claude showed")));
    }

    /// A key of Claude's gives the keys to the view it opens, and to
    /// nothing else. On 2026-11-21 any screen that was no input row took
    /// them for 3 s after any such key: a question that came 2 s after
    /// Ctrl+T took them from a box being typed in, and "f2" of the text
    /// picked its second answer (the review of that day).
    #[gpui::test]
    async fn a_key_of_claudes_gives_the_keys_only_to_the_view_it_opens(cx: &mut TestAppContext) {
        let (input, terminal, view, mut cx) = open_box(cx).await;
        let idle = prompt("⏵⏵ bypass permissions on (shift+tab to cycle)");
        let picker = "  Select model\n  Your pick is the default for new sessions.\n\n    4. Sonnet\n  ❯ 5. Haiku ✔\n\n  s to use this session only · Enter to save · Esc to cancel\n";
        let in_box = |cx: &mut VisualTestContext| {
            cx.update(|window, cx| {
                (
                    !view.read(cx).terminal_is_focused(window),
                    input.read(cx).message_editor.read(cx).text(cx),
                    input.read(cx).note_text(window, cx),
                )
            })
        };
        show(&idle, &terminal, &mut cx);

        // A key that opens nothing, typing after it, and a question comes:
        // the keys stay in the box, with all that was typed, and the
        // question is as it came.
        cx.dispatch_action(ToggleTasks);
        cx.simulate_input("ab2cd2");
        sent(&terminal, &mut cx);
        show(QUESTION, &terminal, &mut cx);
        cx.simulate_input("ef2");
        cx.executor().advance_clock(SIZE_CLAIM_DELAY);
        cx.run_until_parked();
        assert_eq!(
            in_box(&mut cx),
            (true, "ab2cd2ef2".to_string(), Some("Claude is asking above".to_string()))
        );
        assert!(sent(&terminal, &mut cx).is_empty());

        // A key that opens a view, and a question comes instead: the keys
        // stay in the box all the same.
        show(&idle, &terminal, &mut cx);
        cx.dispatch_action(PickModel);
        sent(&terminal, &mut cx);
        show(QUESTION, &terminal, &mut cx);
        cx.executor().advance_clock(SIZE_CLAIM_DELAY);
        cx.run_until_parked();
        assert_eq!(in_box(&mut cx).0, true);
        assert!(sent(&terminal, &mut cx).is_empty());

        // Its own view takes them, with the text left in the box, and the
        // box has them back with Claude's input row.
        show(&idle, &terminal, &mut cx);
        cx.dispatch_action(PickModel);
        show(picker, &terminal, &mut cx);
        cx.update(|window, cx| assert!(view.read(cx).terminal_is_focused(window)));
        show(&idle, &terminal, &mut cx);
        assert_eq!(in_box(&mut cx).0, true);
        assert_eq!(in_box(&mut cx).1, "ab2cd2ef2");

        // What you type after the key ends the wait: the view shows, and
        // the keys stay where you type.
        cx.dispatch_action(PickModel);
        cx.simulate_input("g");
        show(picker, &terminal, &mut cx);
        cx.executor().advance_clock(SIZE_CLAIM_DELAY);
        cx.run_until_parked();
        assert_eq!(in_box(&mut cx).0, true);
        assert_eq!(in_box(&mut cx).1, "ab2cd2ef2g");
    }

    /// A key of Claude's pressed in the box while Claude asks leaves the
    /// question as it is. On 2026-11-21 Alt+P and Alt+O went to it, and
    /// Claude Code declined the question on their Escape (the review of
    /// that day).
    #[gpui::test]
    async fn a_key_of_claudes_leaves_a_question_alone(cx: &mut TestAppContext) {
        let (input, terminal, view, mut cx) = open_box(cx).await;
        let idle = prompt("⏵⏵ bypass permissions on (shift+tab to cycle)");
        let state = |cx: &mut VisualTestContext| {
            cx.update(|window, cx| {
                (
                    !view.read(cx).terminal_is_focused(window),
                    input.read(cx).message_editor.read(cx).text(cx),
                    input.read(cx).flash.as_ref().map(|flash| flash.to_string()),
                )
            })
        };
        let asks = Some("Claude asks something above: the key wasn't sent".to_string());
        show(&idle, &terminal, &mut cx);
        cx.simulate_input("my next draft");
        show(QUESTION, &terminal, &mut cx);
        sent(&terminal, &mut cx);
        let rows_before = terminal.read_with(&cx, |terminal, _| screen_rows(terminal));

        // With a draft in the box: the question gets nothing, the draft
        // stays, the keys stay, and the bottom row says why.
        cx.dispatch_action(PickModel);
        assert_eq!(state(&mut cx), (true, "my next draft".to_string(), asks.clone()));
        cx.dispatch_action(ToggleFastMode);
        cx.dispatch_action(ToggleThinking);
        cx.dispatch_action(ToggleTasks);
        cx.dispatch_action(RedrawScreen);
        cx.dispatch_action(StopBackgroundAgents);
        cx.dispatch_action(ShowTranscript);
        cx.dispatch_action(SendQueuedNow);
        assert_eq!(state(&mut cx), (true, "my next draft".to_string(), asks.clone()));
        assert!(sent(&terminal, &mut cx).is_empty());

        // With an empty box you came back to (Ctrl+G): the same, and no
        // letter comes into the box.
        input.update_in(&mut cx, |input, window, cx| {
            input
                .message_editor
                .update(cx, |editor, cx| editor.clear(window, cx))
        });
        cx.run_until_parked();
        cx.simulate_keystrokes("alt-p alt-o");
        cx.dispatch_action(RunInBackground);
        assert_eq!(state(&mut cx), (true, String::new(), asks));
        assert!(sent(&terminal, &mut cx).is_empty());
        assert_eq!(
            terminal.read_with(&cx, |terminal, _| screen_rows(terminal)),
            rows_before
        );

        // In the transcript, which Ctrl+O opened, Ctrl+O from the box
        // closes it; the other keys aren't for it.
        show(
            &format!("{RULE}\n  Showing detailed transcript · ctrl+o to toggle · ↑/↓ to scroll\n"),
            &terminal,
            &mut cx,
        );
        cx.update(|window, cx| input.read(cx).message_editor.focus_handle(cx).focus(window, cx));
        cx.run_until_parked();
        cx.dispatch_action(PickModel);
        assert!(sent(&terminal, &mut cx).is_empty());
        assert_eq!(
            state(&mut cx).2.as_deref(),
            Some("Claude doesn't show its input row: the key wasn't sent")
        );
        cx.dispatch_action(ShowTranscript);
        assert_eq!(sent(&terminal, &mut cx), ["\x0f"]);
    }

    #[gpui::test]
    async fn ctrl_b_moves_a_running_command_to_the_background_also_with_text(
        cx: &mut TestAppContext,
    ) {
        let (input, terminal, _view, mut cx) = open_box(cx).await;
        let running = |hint: &str| {
            format!(
                "● Bash(ping -c 40 127.0.0.1)\n  ⎿  Running… {hint}\n✻ Flowing… (3s)\n{}",
                prompt("⏵⏵ bypass permissions on · esc to interrupt")
            )
        };
        show(&running("(ctrl+b to run in background)"), &terminal, &mut cx);
        cx.simulate_input("next one");
        cx.simulate_keystrokes("ctrl-b");
        assert_eq!(sent(&terminal, &mut cx), ["\x02"]);
        input.read_with(&cx, |input, cx| {
            assert_eq!(input.message_editor.read(cx).text(cx), "next one")
        });
        // With nothing Claude offers to move, the key isn't Claude's.
        show(&running(""), &terminal, &mut cx);
        cx.simulate_keystrokes("ctrl-b");
        assert!(sent(&terminal, &mut cx).is_empty());
    }

    #[gpui::test]
    async fn keys_that_cannot_go_say_why(cx: &mut TestAppContext) {
        let (input, terminal, _view, mut cx) = open_box(cx).await;
        show(
            &prompt("⏵⏵ bypass permissions on (shift+tab to cycle)"),
            &terminal,
            &mut cx,
        );
        // Typed a moment ago, so the question that comes leaves the keys
        // in the box.
        cx.simulate_input("next one");
        show(
            "Do you want to create note.txt?\n❯ 1. Yes\n  2. No\n\nEsc to cancel",
            &terminal,
            &mut cx,
        );
        cx.simulate_keystrokes("shift-tab");
        assert!(sent(&terminal, &mut cx).is_empty());
        input.read_with(&cx, |input, _| {
            assert_eq!(
                input.flash.as_deref(),
                Some("Claude asks something above: Ctrl+G to use Shift+Tab there")
            )
        });
        // The note goes by itself.
        cx.executor().advance_clock(KEY_HINT + Duration::from_millis(100));
        cx.run_until_parked();
        input.read_with(&cx, |input, _| assert_eq!(input.flash, None));
    }

    #[gpui::test]
    async fn sending_right_away_from_an_empty_box_sends_claudes_queue(cx: &mut TestAppContext) {
        let (_input, terminal, _view, mut cx) = open_box(cx).await;
        show(
            &format!(
                "✻ Flowing… (3s · thinking)\n{}",
                prompt("⏵⏵ bypass permissions on · esc to interrupt")
            ),
            &terminal,
            &mut cx,
        );
        let send_right_away = if cfg!(target_os = "macos") {
            "cmd-shift-enter"
        } else {
            "ctrl-shift-enter"
        };
        cx.simulate_keystrokes(send_right_away);
        cx.run_until_parked();
        assert_eq!(sent(&terminal, &mut cx), ["\x18\x13"]);
    }

    /// A click on the mode tag puts the keys into the box and sends Claude
    /// nothing: the mode changes by Shift+Tab alone. Until 2026-11-22 a
    /// click was Claude's next mode, and the usage record of eight days
    /// had three rounds of five clicks from Bypass back to Bypass, each
    /// right before a paste into the box (the owner's choice, see the mode
    /// tag in DESIGN.md).
    #[gpui::test]
    async fn a_click_on_the_mode_tag_only_puts_the_keys_into_the_box(cx: &mut TestAppContext) {
        let (input, terminal, view, mut cx) = open_box(cx).await;
        show(
            &prompt("⏵⏵ bypass permissions on (shift+tab to cycle)"),
            &terminal,
            &mut cx,
        );
        cx.update(|window, cx| view.focus_handle(cx).focus(window, cx));
        cx.run_until_parked();
        usage::take();
        let tag = cx
            .debug_bounds("claude-input-mode")
            .expect("the box shows the mode tag");
        cx.simulate_click(tag.center(), gpui::Modifiers::none());
        cx.run_until_parked();
        assert_eq!(sent(&terminal, &mut cx), Vec::<String>::new());
        cx.update(|window, cx| {
            assert!(
                input
                    .read(cx)
                    .message_editor
                    .focus_handle(cx)
                    .contains_focused(window, cx)
            );
        });
        let lines = usage::take();
        assert!(
            lines
                .iter()
                .any(|line| line["name"] == "mode-tag" && line["via"] == "pointer"),
            "{lines:?}"
        );
        assert!(
            lines.iter().all(|line| line["name"] != "cycle-mode"),
            "{lines:?}"
        );

        cx.simulate_keystrokes("shift-tab");
        cx.run_until_parked();
        assert_eq!(sent(&terminal, &mut cx), ["\x1b[Z"]);
    }

    /// Tab in the empty box and Up at the session's first message do
    /// nothing, and the usage record says so. On 2026-11-21 a reviewer
    /// found the first with no line at all and the second with its
    /// `previous-message` alone, as for an Up that showed a message.
    #[gpui::test]
    async fn keys_that_do_nothing_in_the_box_leave_a_line(cx: &mut TestAppContext) {
        let (input, terminal, _view, mut cx) = open_box(cx).await;
        let idle = prompt("⏵⏵ bypass permissions on (shift+tab to cycle)");
        show(&idle, &terminal, &mut cx);
        cx.update(|window, cx| input.read(cx).message_editor.focus_handle(cx).focus(window, cx));
        cx.run_until_parked();
        let no_effect = || -> Vec<(String, String)> {
            usage::take()
                .iter()
                .filter(|line| line["name"] == "no-effect")
                .map(|line| {
                    (
                        line["action"].as_str().unwrap_or_default().to_string(),
                        line["why"].as_str().unwrap_or_default().to_string(),
                    )
                })
                .collect()
        };
        usage::take();

        cx.simulate_keystrokes("tab");
        assert_eq!(no_effect(), [("tab".to_string(), "the box is empty".to_string())]);
        input.read_with(&cx, |input, cx| assert_eq!(input.text(cx), ""));

        // One message sent: Up shows it, and the next Up has nothing
        // before it.
        cx.simulate_input("say only ONE");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        show(&idle, &terminal, &mut cx);
        sent(&terminal, &mut cx);
        usage::take();
        cx.simulate_keystrokes("up");
        input.read_with(&cx, |input, cx| assert_eq!(input.text(cx), "say only ONE"));
        assert!(no_effect().is_empty());
        cx.simulate_keystrokes("up");
        input.read_with(&cx, |input, cx| assert_eq!(input.text(cx), "say only ONE"));
        assert_eq!(
            no_effect(),
            [(
                "previous-message".to_string(),
                "the session's first message shows".to_string()
            )]
        );
        assert!(sent(&terminal, &mut cx).is_empty());
    }

    /// The usage record tells when the keys leave the box for the terminal
    /// and come back, and who moved them; a key the box does nothing with;
    /// and text in Claude's input row that the box hides. Until 2026-11-21
    /// it had none of these, and the Escapes of that day that did nothing
    /// in the box, and the way to the terminal after them, left no line.
    #[gpui::test]
    async fn the_usage_record_tells_of_keys_that_leave_the_box(cx: &mut TestAppContext) {
        let (input, terminal, view, mut cx) = open_box(cx).await;
        let idle = prompt("⏵⏵ bypass permissions on (shift+tab to cycle)");
        show(&idle, &terminal, &mut cx);
        cx.update(|window, cx| input.read(cx).message_editor.focus_handle(cx).focus(window, cx));
        cx.run_until_parked();
        usage::take();
        let names = |lines: &[serde_json::Value]| -> Vec<String> {
            lines
                .iter()
                .filter_map(|line| line["name"].as_str().map(str::to_string))
                .collect()
        };

        // An Escape with text in the box at an idle Claude is the first
        // of the two that clear the box, and Claude's history search
        // doesn't open from a box with text: a key with no effect.
        cx.simulate_input("half a message");
        cx.simulate_keystrokes("escape");
        cx.dispatch_action(SearchHistory);
        assert!(sent(&terminal, &mut cx).is_empty());
        let lines = usage::take();
        assert_eq!(names(&lines), ["escape", "no-effect"]);
        assert_eq!(lines[0]["screen"], "prompt");
        assert_eq!(lines[0]["mode"], "Bypass");
        assert_eq!(lines[0]["keys"], "box");
        assert_eq!(lines[1]["action"], "search-history");
        assert_eq!(
            lines[1]["why"],
            "Ctrl+R searches Claude's history from an empty box"
        );

        // You go to the terminal, as with Ctrl+G or a click, and back.
        cx.update(|window, cx| view.read(cx).terminal_focus_handle().focus(window, cx));
        cx.run_until_parked();
        cx.update(|window, cx| input.read(cx).message_editor.focus_handle(cx).focus(window, cx));
        cx.run_until_parked();
        let lines = usage::take();
        assert_eq!(names(&lines), ["keys-to-terminal", "keys-to-box"]);
        assert!(lines.iter().all(|line| line["kind"] == "action"), "{lines:?}");

        // A question takes them: the box moved them, and brings them back
        // with Claude's input row.
        input.update_in(&mut cx, |input, window, cx| {
            input
                .message_editor
                .update(cx, |editor, cx| editor.clear(window, cx))
        });
        cx.run_until_parked();
        input.update(&mut cx, |input, _| input.last_edit = None);
        show(QUESTION, &terminal, &mut cx);
        cx.executor()
            .advance_clock(SIZE_CLAIM_DELAY + SIZE_CLAIM_HOLD);
        cx.run_until_parked();
        show(&idle, &terminal, &mut cx);
        let lines = usage::take();
        let moves: Vec<_> = lines
            .iter()
            .filter(|line| line["name"].as_str().is_some_and(|name| name.starts_with("keys-to-")))
            .map(|line| (line["name"].as_str(), line["kind"].as_str(), line["why"].as_str()))
            .collect();
        assert_eq!(
            moves,
            [
                (Some("keys-to-terminal"), Some("event"), Some("question")),
                (Some("keys-to-box"), Some("event"), Some("input-row-back")),
            ]
        );

        // Text in Claude's input row, which the box hides, once for each
        // time it comes.
        let holds = format!("{RULE}\n❯ typed there\n{RULE}\n  ⏵⏵ bypass permissions on (shift+tab to cycle)\n");
        show(&holds, &terminal, &mut cx);
        show(&holds, &terminal, &mut cx);
        let lines = usage::take();
        let held: Vec<_> = lines
            .iter()
            .filter(|line| line["name"] == "text-in-claude-input")
            .collect();
        assert_eq!(held.len(), 1, "{lines:?}");
        assert_eq!(held[0]["chars"], 11);
        assert_eq!(held[0]["box_chars"], 0);
        assert_eq!(held[0]["terminal_has_keys"], false);
    }

    #[gpui::test]
    async fn the_message_claude_goes_back_to_comes_into_the_box(cx: &mut TestAppContext) {
        let (input, terminal, _view, mut cx) = open_box(cx).await;
        let idle = prompt("⏵⏵ bypass permissions on (shift+tab to cycle)");
        let (list, confirm) = rewind_screens();
        let holds = |text: &str| {
            format!("{RULE}\n❯ {text}\n{RULE}\n  ⏵⏵ bypass permissions on (shift+tab to cycle)\n")
        };
        let only_clears = |keys: Vec<String>| {
            !keys.is_empty() && keys.iter().all(|keys| keys.chars().all(|key| key == '\x15'))
        };
        show(&idle, &terminal, &mut cx);
        for message in ["say only ONE", "say only TWO"] {
            cx.simulate_input(message);
            cx.simulate_keystrokes("enter");
            cx.run_until_parked();
            assert_eq!(sent(&terminal, &mut cx), [&format!("{message} "), "\r"]);
            show(&took(message), &terminal, &mut cx);
        }

        // The list closed with Escape: nothing comes.
        show(&list, &terminal, &mut cx);
        show(&idle, &terminal, &mut cx);
        assert!(sent(&terminal, &mut cx).is_empty());
        input.read_with(&cx, |input, cx| {
            assert_eq!(input.message_editor.read(cx).text(cx), "")
        });

        // You go back to the second message: Claude puts it into its input
        // row, which the box hides, and it comes into the box, to be
        // changed.
        show(&list, &terminal, &mut cx);
        show(&confirm, &terminal, &mut cx);
        show(&holds("say only TWO"), &terminal, &mut cx);
        cx.executor().advance_clock(Duration::from_secs(1));
        cx.run_until_parked();
        assert!(only_clears(sent(&terminal, &mut cx)));
        input.read_with(&cx, |input, cx| {
            assert_eq!(input.message_editor.read(cx).text(cx), "say only TWO")
        });
        show(&idle, &terminal, &mut cx);
        cx.update(|window, cx| input.read(cx).message_editor.focus_handle(cx).focus(window, cx));
        cx.run_until_parked();
        cx.simulate_input(" again");
        input.read_with(&cx, |input, cx| {
            assert_eq!(input.message_editor.read(cx).text(cx), "say only TWO again")
        });
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert_eq!(sent(&terminal, &mut cx), ["say only TWO again ", "\r"]);
        show(&took("say only TWO again"), &terminal, &mut cx);

        // With the next message half written in the box, that stays, and
        // the message only goes from Claude's input row.
        cx.simulate_input("next");
        show(&list, &terminal, &mut cx);
        show(&holds("say only ONE"), &terminal, &mut cx);
        cx.executor().advance_clock(Duration::from_secs(1));
        cx.run_until_parked();
        assert!(only_clears(sent(&terminal, &mut cx)));
        input.read_with(&cx, |input, cx| {
            assert_eq!(input.message_editor.read(cx).text(cx), "next")
        });
        show(&idle, &terminal, &mut cx);
        cx.update(|window, cx| input.read(cx).message_editor.focus_handle(cx).focus(window, cx));
        cx.run_until_parked();
        input.update_in(&mut cx, |input, window, cx| {
            input
                .message_editor
                .update(cx, |editor, cx| editor.clear(window, cx))
        });
        cx.run_until_parked();

        // A message the box doesn't know comes as its rows show it; one
        // Claude shows only a part of stays in Claude's input row.
        show(&list, &terminal, &mut cx);
        show(&holds("from long ago"), &terminal, &mut cx);
        cx.executor().advance_clock(Duration::from_secs(1));
        cx.run_until_parked();
        assert!(only_clears(sent(&terminal, &mut cx)));
        input.read_with(&cx, |input, cx| {
            assert_eq!(input.message_editor.read(cx).text(cx), "from long ago")
        });
        show(&idle, &terminal, &mut cx);
        cx.update(|window, cx| input.read(cx).message_editor.focus_handle(cx).focus(window, cx));
        cx.run_until_parked();
        input.update_in(&mut cx, |input, window, cx| {
            input
                .message_editor
                .update(cx, |editor, cx| editor.clear(window, cx))
        });
        cx.run_until_parked();
        show(&list, &terminal, &mut cx);
        show(&holds("from long ago\n  on two rows"), &terminal, &mut cx);
        cx.executor().advance_clock(Duration::from_secs(1));
        cx.run_until_parked();
        assert!(only_clears(sent(&terminal, &mut cx)));
        input.read_with(&cx, |input, cx| {
            assert_eq!(input.message_editor.read(cx).text(cx), "from long ago\non two rows")
        });
        show(&idle, &terminal, &mut cx);
        input.update_in(&mut cx, |input, window, cx| {
            input
                .message_editor
                .update(cx, |editor, cx| editor.clear(window, cx))
        });
        cx.run_until_parked();
        show(&list, &terminal, &mut cx);
        show(
            &format!(
                "{RULE}\n❯ the end of a tall text\n  nobody sent from here\n─── ↓ 21 more {RULE}\n  ⏵⏵ bypass permissions on (shift+tab to cycle)\n"
            ),
            &terminal,
            &mut cx,
        );
        cx.executor().advance_clock(Duration::from_secs(1));
        cx.run_until_parked();
        assert!(sent(&terminal, &mut cx).is_empty());
        input.read_with(&cx, |input, cx| {
            assert_eq!(input.message_editor.read(cx).text(cx), "")
        });
    }

    /// "Message @<name>…", which Claude Code shows while you look at an
    /// agent, read as text left in Claude's input row (the review of
    /// 2026-11-21).
    #[gpui::test]
    async fn a_dim_hint_in_claudes_input_row_is_no_text(cx: &mut TestAppContext) {
        let (input, terminal, _view, mut cx) = open_box(cx).await;
        let footer = "  ⏵⏵ bypass permissions on (shift+tab to cycle)";
        show(
            &format!(
                "● Done.\n{RULE}\n❯ \x1b[7mM\x1b[27m\x1b[2message @reviewer…\x1b[22m\n{RULE}\n{footer}\n"
            ),
            &terminal,
            &mut cx,
        );
        input.read_with(&cx, |input, cx| {
            assert_eq!(input.claude_input(), "");
            assert!(matches!(input.screen_now(cx), Screen::Prompt { ref input, .. } if input.is_empty()));
        });
        // The same words typed there are text.
        show(
            &format!("● Done.\n{RULE}\n❯ Message @reviewer…\n{RULE}\n{footer}\n"),
            &terminal,
            &mut cx,
        );
        input.read_with(&cx, |input, _| assert_eq!(input.claude_input(), "Message @reviewer…"));
    }

    /// After a stop of a turn that ran a tool, where Claude puts nothing
    /// back, half a sentence typed in another terminal 2.5 s later was
    /// taken for the stopped message and went into the box (the second
    /// review, 2026-11-22).
    #[gpui::test]
    async fn the_time_for_claudes_message_ends_when_the_screen_shows_none_came(
        cx: &mut TestAppContext,
    ) {
        let (input, terminal, _view, mut cx) = open_box(cx).await;
        let footer = "⏵⏵ bypass permissions on (shift+tab to cycle)";
        let idle = prompt(footer);
        let working = format!(
            "✻ Flowing… (3s · thinking)\n{}",
            prompt("⏵⏵ bypass permissions on · esc to interrupt")
        );
        let holds = |text: &str| format!("● Done.\n{RULE}\n❯ {text}\n{RULE}\n  {footer}\n");
        let untouched = |input: &Entity<ClaudeInput>, terminal: &Entity<Terminal>, cx: &mut VisualTestContext| {
            cx.executor().advance_clock(Duration::from_secs(1));
            cx.run_until_parked();
            let keys = sent(terminal, cx);
            assert!(keys.is_empty(), "{keys:?}");
            input.read_with(cx, |input, cx| {
                assert_eq!(input.message_editor.read(cx).text(cx), "")
            });
        };
        show(&idle, &terminal, &mut cx);
        cx.simulate_input("say only ONE");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        show(&working, &terminal, &mut cx);
        sent(&terminal, &mut cx);

        // A stop that puts nothing back: text someone types there within
        // the 10 s is nobody's message.
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        assert_eq!(sent(&terminal, &mut cx), ["\x1b"]);
        show(&idle, &terminal, &mut cx);
        show(&holds("hello from the other termi"), &terminal, &mut cx);
        untouched(&input, &terminal, &mut cx);
        // Nor is a message the box knows, once the stop took effect a
        // second ago: Claude would have put it back with the idle screen.
        show(&holds("say only ONE"), &terminal, &mut cx);
        untouched(&input, &terminal, &mut cx);

        // Claude's list for going back, closed with Escape: its input row
        // shows again as it was, and what comes after is nobody's.
        show(&idle, &terminal, &mut cx);
        cx.executor().advance_clock(Duration::from_secs(12));
        cx.run_until_parked();
        let (list, _) = rewind_screens();
        show(&list, &terminal, &mut cx);
        show(&idle, &terminal, &mut cx);
        show(&holds("typed by someone"), &terminal, &mut cx);
        untouched(&input, &terminal, &mut cx);

        // Up for Claude's queue: while the queue's rows still show, the
        // text there is not the queue's.
        show(&idle, &terminal, &mut cx);
        let queued = |row: &str| {
            format!(
                "✻ Flowing… (3s · thinking)\n❯ say only Q3\n  ⎿  Queued · ctrl+x ctrl+s to send now\n{RULE}\n❯ {row}\n{RULE}\n  ⏵⏵ bypass permissions on · esc to interrupt\n"
            )
        };
        show(&queued(""), &terminal, &mut cx);
        cx.simulate_keystrokes("up");
        cx.run_until_parked();
        assert_eq!(sent(&terminal, &mut cx), ["\x1b[A"]);
        show(&queued("typed there meanwhile"), &terminal, &mut cx);
        untouched(&input, &terminal, &mut cx);
    }

    /// Half a sentence typed with a pause in a plain terminal attached to
    /// the session (`claude attach` outside Zed) was cleared from Claude's
    /// input row after a second and taken into this box, and Claude got
    /// the other half (the review of 2026-11-21).
    #[gpui::test]
    async fn text_in_claudes_input_row_from_elsewhere_stays(cx: &mut TestAppContext) {
        let (input, terminal, _view, mut cx) = open_box(cx).await;
        let idle = prompt("⏵⏵ bypass permissions on (shift+tab to cycle)");
        let holds = |text: &str| {
            format!("{RULE}\n❯ {text}\n{RULE}\n  ⏵⏵ bypass permissions on (shift+tab to cycle)\n")
        };
        show(&idle, &terminal, &mut cx);
        show(&holds("typing in the other termi"), &terminal, &mut cx);
        cx.executor().advance_clock(Duration::from_secs(5));
        cx.run_until_parked();
        assert!(sent(&terminal, &mut cx).is_empty());
        input.read_with(&cx, |input, cx| {
            assert_eq!(input.message_editor.read(cx).text(cx), "")
        });
        cx.update(|window, cx| {
            assert_eq!(
                input.read(cx).note_text(window, cx).as_deref(),
                Some("Text waits in Claude's input")
            )
        });

        // A message sent while the text there still changes waits, so
        // that the sentence isn't cut off.
        show(&holds("typing in the other terminal goes"), &terminal, &mut cx);
        cx.simulate_input("say only Y");
        cx.simulate_keystrokes("enter");
        cx.executor().advance_clock(Duration::from_millis(800));
        cx.run_until_parked();
        assert!(sent(&terminal, &mut cx).is_empty());
        cx.update(|window, cx| {
            assert_eq!(
                input.read(cx).note_text(window, cx).as_deref(),
                Some("Waits while Claude's input row changes")
            )
        });
        // Once it paused, the message goes alone: the text there goes
        // into the box's history first, and the box says so.
        for _ in 0..15 {
            cx.executor().advance_clock(Duration::from_millis(100));
            cx.run_until_parked();
        }
        let cleared = sent(&terminal, &mut cx);
        assert!(
            !cleared.is_empty() && cleared.concat().bytes().all(|byte| byte == 0x15),
            "{cleared:?}"
        );
        cx.update(|window, cx| {
            assert_eq!(
                input.read(cx).note_text(window, cx).as_deref(),
                Some("The text in Claude's input row is in the history. Up brings it back.")
            )
        });
        show(&idle, &terminal, &mut cx);
        for _ in 0..10 {
            cx.executor().advance_clock(Duration::from_millis(100));
            cx.run_until_parked();
        }
        assert_eq!(sent(&terminal, &mut cx), ["say only Y ", "\r"]);
        input.read_with(&cx, |input, _| {
            assert!(
                input.sent.contains(&"typing in the other terminal goes".to_string()),
                "{:?}",
                input.sent
            )
        });
    }

    /// A tab that watched and takes the session over: the text another Mac
    /// left in Claude's input row was cleared as soon as you typed in the
    /// box (the second review, 2026-11-22).
    #[gpui::test]
    async fn a_tab_that_watched_leaves_what_it_finds_in_claudes_input_row(
        cx: &mut TestAppContext,
    ) {
        let (input, terminal, view, mut cx) = open_box(cx).await;
        let footer = "⏵⏵ bypass permissions on (shift+tab to cycle)";
        show(&prompt(footer), &terminal, &mut cx);
        terminal.update(&mut cx, |terminal, cx| {
            terminal.write_output(
                format!("\x1b]0;{}\x07", crate::remote::WATCHING_TITLE).as_bytes(),
                cx,
            )
        });
        show(
            "Shown in another tab or on another Mac. Press Enter to show it here.",
            &terminal,
            &mut cx,
        );
        // The keys go to the watching tab's terminal and back, as with a
        // click on each.
        cx.update(|window, cx| view.read(cx).terminal_focus_handle().focus(window, cx));
        cx.run_until_parked();
        cx.update(|window, cx| input.read(cx).message_editor.focus_handle(cx).focus(window, cx));
        cx.run_until_parked();
        sent(&terminal, &mut cx);
        // The tab shows the session again, with the other Mac's text.
        terminal.update(&mut cx, |terminal, cx| {
            terminal.write_output(b"\x1b]0;claude\x07", cx)
        });
        show(
            &format!("● Done.\n{RULE}\n❯ left in the row by the second Mac\n{RULE}\n  {footer}\n"),
            &terminal,
            &mut cx,
        );
        cx.executor().advance_clock(Duration::from_secs(1));
        cx.run_until_parked();
        assert!(sent(&terminal, &mut cx).is_empty());
        input.read_with(&cx, |input, cx| {
            assert_eq!(input.message_editor.read(cx).text(cx), "");
            assert!(input.keys_back.is_none());
        });
        cx.update(|window, cx| {
            assert_eq!(
                input.read(cx).note_text(window, cx).as_deref(),
                Some("Text waits in Claude's input")
            )
        });
    }

    /// What you typed into Claude's own input row, after Ctrl+G or a click
    /// on the terminal, comes into the box when the keys come back: the
    /// owner's rule of 2026-10-18 that nothing typed into a Claude tab's
    /// terminal stays in a hidden row.
    #[gpui::test]
    async fn text_you_left_in_claudes_input_row_comes_into_the_box(cx: &mut TestAppContext) {
        let (input, terminal, view, mut cx) = open_box(cx).await;
        let idle = prompt("⏵⏵ bypass permissions on (shift+tab to cycle)");
        let holds = |text: &str| {
            format!("{RULE}\n❯ {text}\n{RULE}\n  ⏵⏵ bypass permissions on (shift+tab to cycle)\n")
        };
        let only_clears = |keys: Vec<String>| {
            !keys.is_empty() && keys.iter().all(|keys| keys.chars().all(|key| key == '\x15'))
        };
        let to_terminal = |cx: &mut VisualTestContext| {
            cx.update(|window, cx| view.read(cx).terminal_focus_handle().focus(window, cx));
            cx.run_until_parked();
        };
        let to_box = |cx: &mut VisualTestContext| {
            cx.update(|window, cx| input.read(cx).message_editor.focus_handle(cx).focus(window, cx));
            cx.run_until_parked();
        };
        show(&idle, &terminal, &mut cx);
        to_terminal(&mut cx);
        show(&holds("typed there"), &terminal, &mut cx);
        assert!(sent(&terminal, &mut cx).is_empty());
        to_box(&mut cx);
        assert!(only_clears(sent(&terminal, &mut cx)));
        input.read_with(&cx, |input, cx| {
            assert_eq!(input.message_editor.read(cx).text(cx), "typed there")
        });

        // With text in the box, that stays, and what you left there goes
        // into the box's history, which the bottom row says: until
        // 2026-11-21 it went without a word.
        show(&idle, &terminal, &mut cx);
        to_terminal(&mut cx);
        show(&holds("row text B"), &terminal, &mut cx);
        to_box(&mut cx);
        assert!(only_clears(sent(&terminal, &mut cx)));
        input.read_with(&cx, |input, cx| {
            assert_eq!(input.message_editor.read(cx).text(cx), "typed there");
            assert!(input.sent.contains(&"row text B".to_string()), "{:?}", input.sent);
        });
        cx.update(|window, cx| {
            assert_eq!(
                input.read(cx).note_text(window, cx).as_deref(),
                Some("The text in Claude's input row is in the history. Up brings it back.")
            )
        });

        // Shell mode: a Backspace leaves it, and the "!" comes with the
        // command.
        show(&idle, &terminal, &mut cx);
        input.update_in(&mut cx, |input, window, cx| {
            input
                .message_editor
                .update(cx, |editor, cx| editor.clear(window, cx))
        });
        to_terminal(&mut cx);
        show(
            &format!("{RULE}\n! echo hi2\n{RULE}\n  ! for shell mode\n"),
            &terminal,
            &mut cx,
        );
        to_box(&mut cx);
        let keys = sent(&terminal, &mut cx).concat();
        assert!(keys.starts_with('\x15') && keys.ends_with('\x7f'), "{keys:?}");
        input.read_with(&cx, |input, cx| {
            assert_eq!(input.message_editor.read(cx).text(cx), "!echo hi2")
        });

        // What stood there before the keys went to the terminal isn't
        // yours.
        show(&idle, &terminal, &mut cx);
        input.update_in(&mut cx, |input, window, cx| {
            input
                .message_editor
                .update(cx, |editor, cx| editor.clear(window, cx))
        });
        cx.executor().advance_clock(Duration::from_secs(5));
        cx.run_until_parked();
        show(&holds("someone else's"), &terminal, &mut cx);
        to_terminal(&mut cx);
        to_box(&mut cx);
        assert!(sent(&terminal, &mut cx).is_empty());
        input.read_with(&cx, |input, cx| {
            assert_eq!(input.message_editor.read(cx).text(cx), "")
        });
    }

    /// A backslash or a word such as ":hea" at the end of a message made
    /// Claude's Enter a new line or a pick from its emoji list (the sweep
    /// of 2026-11-21); after a space it sends.
    #[gpui::test]
    async fn a_message_goes_with_a_space_at_its_end(cx: &mut TestAppContext) {
        let (input, terminal, _view, mut cx) = open_box(cx).await;
        let idle = prompt("⏵⏵ bypass permissions on (shift+tab to cycle)");
        show(&idle, &terminal, &mut cx);
        for message in ["say only B1\\", "say only CO1 :hea"] {
            cx.simulate_input(message);
            cx.simulate_keystrokes("enter");
            cx.run_until_parked();
            assert_eq!(sent(&terminal, &mut cx), [&format!("{message} "), "\r"]);
            show(&took(message), &terminal, &mut cx);
        }
        // The history has them as you wrote them.
        input.read_with(&cx, |input, _| {
            assert_eq!(input.sent, ["say only B1\\", "say only CO1 :hea"])
        });
    }

    /// A lone "!" only puts Claude's hidden input row into shell mode, and
    /// the next message ran as a shell command (the sweep of 2026-11-21).
    /// It stays in the box, which says why, and nothing reaches Claude's
    /// input row; the next message goes alone. Until 2026-11-22 the box
    /// pasted it, pressed Enter again after 0.8 s and took it back 3 s
    /// later.
    #[gpui::test]
    async fn a_lone_bang_stays_in_the_box(cx: &mut TestAppContext) {
        let (input, terminal, _view, mut cx) = open_box(cx).await;
        show(&prompt(IDLE_FOOTER), &terminal, &mut cx);
        for text in ["!", " ! ", "!\u{200b}", "\u{feff}!\u{2060} "] {
            cx.simulate_input(text);
            cx.simulate_keystrokes("enter");
            pass(Duration::from_secs(1), &mut cx);
            assert!(sent(&terminal, &mut cx).is_empty());
            input.read_with(&cx, |input, cx| {
                assert_eq!(input.message_editor.read(cx).text(cx), text);
                assert!(input.sending.is_none() && !input.pasted_unconfirmed);
            });
            cx.update(|window, cx| {
                assert_eq!(input.read(cx).note_text(window, cx).as_deref(), Some(LONE_BANG))
            });
            input.update_in(&mut cx, |input, window, cx| {
                let editor = input.message_editor.read(cx).editor().clone();
                editor.update(cx, |editor, cx| editor.set_text("", window, cx));
            });
            cx.run_until_parked();
        }
        // A command behind it goes, and so does the next message.
        for message in ["!ls", "say only SH1"] {
            cx.simulate_input(message);
            cx.simulate_keystrokes("enter");
            cx.run_until_parked();
            assert_eq!(sent(&terminal, &mut cx), [&format!("{message} "), "\r"]);
            show(&took(message), &terminal, &mut cx);
        }
        input.update_in(&mut cx, |input, window, cx| {
            assert!(input.send_text(" !  ", window, cx).is_err());
            assert!(input.queued.is_empty());
        });
    }

    /// Text Claude keeps in its input row that the box can't know by its
    /// words: it stays there, with no second Enter and no keys of the box
    /// behind it; after 5 s the bottom row says where it is, for as long
    /// as the row shows it; and the next message waits for the row to
    /// show without it, with no key written, and comes back into the box
    /// after 10 s with the reason. Until 2026-11-22 the box pressed Enter
    /// again after 0.8 s and took the message back 3 s later; for a day
    /// after that the next message cleared it out of Claude's input row.
    #[gpui::test]
    async fn a_message_claude_keeps_holds_the_next_one_back(cx: &mut TestAppContext) {
        let (input, terminal, _view, mut cx) = open_box(cx).await;
        show(&prompt(IDLE_FOOTER), &terminal, &mut cx);
        cx.simulate_input("say only KEEP1");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert_eq!(sent(&terminal, &mut cx), ["say only KEEP1 ", "\r"]);
        show(&holds("say only KEEP1"), &terminal, &mut cx);
        pass(Duration::from_secs(4), &mut cx);
        assert!(sent(&terminal, &mut cx).is_empty());
        cx.update(|window, cx| assert_eq!(input.read(cx).note_text(window, cx), None));
        input.read_with(&cx, |input, _| assert!(input.pasted_unconfirmed));
        pass(Duration::from_secs(1), &mut cx);
        cx.update(|window, cx| {
            assert_eq!(
                input.read(cx).note_text(window, cx).as_deref(),
                Some("Your message is still in Claude's input row")
            )
        });
        input.read_with(&cx, |input, cx| {
            assert_eq!(input.message_editor.read(cx).text(cx), "");
            assert!(!input.pasted_unconfirmed);
        });
        // For as long as the row shows it.
        pass(Duration::from_secs(40), &mut cx);
        assert!(sent(&terminal, &mut cx).is_empty());
        cx.update(|window, cx| {
            assert_eq!(
                input.read(cx).note_text(window, cx).as_deref(),
                Some("Your message is still in Claude's input row")
            )
        });
        // The next message waits, and no key goes to the row meanwhile.
        cx.simulate_input("say only NEXT1");
        cx.simulate_keystrokes("enter");
        pass(Duration::from_secs(9), &mut cx);
        assert!(sent(&terminal, &mut cx).is_empty());
        input.read_with(&cx, |input, _| assert!(input.sending.is_some()));
        pass(Duration::from_secs(2), &mut cx);
        assert!(sent(&terminal, &mut cx).is_empty());
        input.read_with(&cx, |input, cx| {
            assert_eq!(input.message_editor.read(cx).text(cx), "say only NEXT1");
            assert!(input.sending.is_none());
        });
        cx.update(|window, cx| {
            assert_eq!(
                input.read(cx).note_text(window, cx).as_deref(),
                Some(
                    "Couldn't send the message: Claude's input row still shows the message before this one. Ctrl+G shows it: Enter there sends it, Ctrl+U clears a row of it"
                )
            )
        });
    }

    /// Over a lagging link the row shows a message Claude took long ago:
    /// the next message waits, sends no key and says nothing of a text
    /// taken out, and goes once a screen shows the row without the
    /// message. For a day up to 2026-11-23 the box sent Ctrl+U for each
    /// row and said "The text in Claude's input row is in the history",
    /// 5 times in about 14 sends over slow links (a review in a real Zed).
    #[gpui::test]
    async fn the_next_message_goes_once_the_row_shows_without_the_one_before(
        cx: &mut TestAppContext,
    ) {
        let (input, terminal, _view, mut cx) = open_box(cx).await;
        show(&prompt(IDLE_FOOTER), &terminal, &mut cx);
        cx.simulate_input("say only STALE1");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert_eq!(sent(&terminal, &mut cx), ["say only STALE1 ", "\r"]);
        show(&holds("say only STALE1"), &terminal, &mut cx);
        pass(Duration::from_secs(6), &mut cx);
        cx.simulate_input("say only NEXT2");
        cx.simulate_keystrokes("enter");
        pass(Duration::from_secs(3), &mut cx);
        assert!(sent(&terminal, &mut cx).is_empty());
        show(&took("say only STALE1"), &terminal, &mut cx);
        pass(Duration::from_millis(500), &mut cx);
        assert_eq!(sent(&terminal, &mut cx), ["say only NEXT2 ", "\r"]);
        input.read_with(&cx, |input, cx| {
            assert_eq!(input.message_editor.read(cx).text(cx), "")
        });
        cx.update(|window, cx| assert_eq!(input.read(cx).note_text(window, cx), None));
    }

    /// Nothing is pasted into a row no screen has shown since the paste
    /// before: at 250 ms and 80 kbit/s (netem) a message of 120 lines took
    /// about 9 s to show in Claude's input row; the message sent 0.1 s
    /// behind it went on after 5 s, found the row half filled and came
    /// back with "holds more text than it shows", or was pasted behind
    /// the long one, which the model then got joined with it, 4247
    /// characters (a review in a real Zed, 2026-11-23). The next message
    /// waits until a screen shows the paste, in the row or taken.
    #[gpui::test]
    async fn the_next_message_waits_until_a_screen_showed_the_one_before(
        cx: &mut TestAppContext,
    ) {
        let (input, terminal, _view, mut cx) = open_box(cx).await;
        show(&prompt(IDLE_FOOTER), &terminal, &mut cx);
        cx.simulate_input("say only SLOW1");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert_eq!(sent(&terminal, &mut cx), ["say only SLOW1 ", "\r"]);
        // The screen stays as it was: nothing of the paste shows.
        cx.simulate_input("say only NEXT3");
        cx.simulate_keystrokes("enter");
        pass(Duration::from_secs(9), &mut cx);
        assert!(sent(&terminal, &mut cx).is_empty());
        input.read_with(&cx, |input, _| assert!(input.sending.is_some()));
        // The paste's echo, then Claude at work on it: the next one goes.
        show(&holds("say only SLOW1"), &terminal, &mut cx);
        pass(Duration::from_secs(1), &mut cx);
        assert!(sent(&terminal, &mut cx).is_empty());
        show(&works_on("say only SLOW1"), &terminal, &mut cx);
        pass(Duration::from_millis(500), &mut cx);
        assert_eq!(sent(&terminal, &mut cx), ["say only NEXT3 ", "\r"]);
    }

    const NO_ANSWER: &str = "Couldn't send the message: Claude's screen doesn't answer: the connection may be down. Send this message again once it is back; Ctrl+G shows the terminal";

    /// The usage record's lines of how a wait behind a paste no screen
    /// showed ended, since the test last asked.
    fn screens_asked() -> Vec<String> {
        usage::take()
            .iter()
            .filter(|line| line["name"] == "screen-asked")
            .map(|line| line["how"].as_str().unwrap_or_default().to_string())
            .collect()
    }

    /// A tab whose Claude is idle, with its input row empty, and no
    /// screen ever showed the message before as the box wrote it: the
    /// owner's tab on the evening of 2026-11-23, and a review's of the
    /// next day (two image paths of which Claude kept one as text, and
    /// two Escapes in another terminal a second later). An idle Claude
    /// draws nothing by itself, so the box asks it to draw its screen
    /// again, once, 10 s after it stopped waiting for a sign, and the
    /// next message goes on the screen that comes: without its Enter,
    /// which follows when the row shows the message alone, as that
    /// screen can still be one from before the paste. Until the evening of
    /// 2026-11-23 the message came back with "Claude hasn't shown the
    /// message before this one yet", four of the owner's; on 2026-11-24
    /// with "The connection gives no sign of the message before this
    /// one", each time it was sent, 3 times of 3 in the review.
    #[gpui::test]
    async fn the_next_message_goes_on_the_screen_claude_draws_when_asked(cx: &mut TestAppContext) {
        let (input, terminal, _view, mut cx) = open_box(cx).await;
        show(&prompt(IDLE_FOOTER), &terminal, &mut cx);
        cx.simulate_input("say only SLOW2");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert_eq!(sent(&terminal, &mut cx), ["say only SLOW2 ", "\r"]);
        cx.simulate_input("say only NEXT4");
        cx.simulate_keystrokes("enter");
        // A screen that was on its way when the paste went is no answer.
        pass(Duration::from_secs(1), &mut cx);
        draw(&prompt(IDLE_FOOTER), &terminal, &mut cx);
        pass(Duration::from_secs(13), &mut cx);
        assert!(sent(&terminal, &mut cx).is_empty());
        input.read_with(&cx, |input, _| {
            assert!(input.sending.is_some() && input.pasted_unshown)
        });
        usage::take();
        // The box asks, once.
        pass(Duration::from_secs(3), &mut cx);
        assert_eq!(sent(&terminal, &mut cx), ["\x0c"]);
        // Claude draws, the row is empty, and the screen comes to rest.
        draw(&prompt(IDLE_FOOTER), &terminal, &mut cx);
        pass(Duration::from_millis(300), &mut cx);
        assert!(sent(&terminal, &mut cx).is_empty());
        pass(Duration::from_millis(700), &mut cx);
        // Without its Enter, which goes once the row shows it alone.
        assert_eq!(sent(&terminal, &mut cx), ["say only NEXT4 "]);
        assert_eq!(screens_asked(), ["row-empty"]);
        pass(Duration::from_secs(2), &mut cx);
        assert!(sent(&terminal, &mut cx).is_empty());
        draw(&holds("say only NEXT4"), &terminal, &mut cx);
        pass(Duration::from_millis(200), &mut cx);
        assert!(sent(&terminal, &mut cx).is_empty());
        pass(Duration::from_millis(300), &mut cx);
        assert_eq!(sent(&terminal, &mut cx), ["\r"]);
        assert_eq!(enters_again(), [("echo-first".to_string(), "message".to_string(), false)]);
        input.read_with(&cx, |input, cx| {
            assert_eq!(input.message_editor.read(cx).text(cx), "")
        });
        // And the one after it at once, when Claude shows that one taken.
        show(&took("say only NEXT4"), &terminal, &mut cx);
        cx.simulate_input("say only NEXT5");
        cx.simulate_keystrokes("enter");
        pass(Duration::from_millis(500), &mut cx);
        assert_eq!(sent(&terminal, &mut cx), ["say only NEXT5 ", "\r"]);
    }

    /// When nothing comes back for 5 s after the box asked, the message
    /// comes back into the box, and says what to do; nothing is pasted.
    /// With all packets lost for 22 s from the Enter on, a message sent
    /// again 3 s later was pasted into the stalled connection on the
    /// evening of 2026-11-23, and Claude got it twice (a review,
    /// 2026-11-24). Nothing of that stays with the tab: sent again, the
    /// box asks again at once, and the message goes on the screen that
    /// comes. With the rule of 2026-11-24 it came back each time it was
    /// sent while Claude was idle, which this test then expected.
    #[gpui::test]
    async fn the_next_message_comes_back_when_claude_draws_nothing_when_asked(
        cx: &mut TestAppContext,
    ) {
        let (input, terminal, _view, mut cx) = open_box(cx).await;
        show(&prompt(IDLE_FOOTER), &terminal, &mut cx);
        cx.simulate_input("say only SLOW3");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert_eq!(sent(&terminal, &mut cx), ["say only SLOW3 ", "\r"]);
        cx.simulate_input("say only NEXT6");
        cx.simulate_keystrokes("enter");
        usage::take();
        pass(Duration::from_secs(19), &mut cx);
        assert_eq!(sent(&terminal, &mut cx), ["\x0c"]);
        input.read_with(&cx, |input, _| assert!(input.sending.is_some()));
        pass(Duration::from_secs(2), &mut cx);
        assert!(sent(&terminal, &mut cx).is_empty());
        input.read_with(&cx, |input, cx| {
            assert_eq!(input.message_editor.read(cx).text(cx), "say only NEXT6");
            assert!(input.sending.is_none());
        });
        cx.update(|window, cx| {
            assert_eq!(input.read(cx).note_text(window, cx).as_deref(), Some(NO_ANSWER))
        });
        assert_eq!(screens_asked(), ["no-answer"]);
        // Sent again: the box asks at once, Claude draws, and it goes.
        cx.simulate_keystrokes("enter");
        pass(Duration::from_millis(300), &mut cx);
        assert_eq!(sent(&terminal, &mut cx), ["\x0c"]);
        draw(&prompt(IDLE_FOOTER), &terminal, &mut cx);
        pass(Duration::from_secs(1), &mut cx);
        assert_eq!(sent(&terminal, &mut cx), ["say only NEXT6 "]);
        show(&holds("say only NEXT6"), &terminal, &mut cx);
        assert_eq!(sent(&terminal, &mut cx), ["\r"]);
        input.read_with(&cx, |input, cx| {
            assert_eq!(input.message_editor.read(cx).text(cx), "")
        });
    }

    /// The screen that comes when the box asks shows other text in
    /// Claude's input row, as the pieces of the message before in
    /// another order: the text goes into the box's history, which the
    /// bottom row says, and the message goes alone.
    #[gpui::test]
    async fn the_next_message_takes_out_other_text_on_the_screen_claude_draws_when_asked(
        cx: &mut TestAppContext,
    ) {
        let (input, terminal, _view, mut cx) = open_box(cx).await;
        show(&prompt(IDLE_FOOTER), &terminal, &mut cx);
        cx.simulate_input("say only SLOW5");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert_eq!(sent(&terminal, &mut cx), ["say only SLOW5 ", "\r"]);
        cx.simulate_input("say only NEXT7");
        cx.simulate_keystrokes("enter");
        pass(Duration::from_secs(16), &mut cx);
        assert_eq!(sent(&terminal, &mut cx), ["\x0c"]);
        draw(&holds("[Image #1] /tmp/nope.png"), &terminal, &mut cx);
        pass(Duration::from_secs(4), &mut cx);
        let cleared = sent(&terminal, &mut cx);
        assert!(
            !cleared.is_empty() && cleared.concat().bytes().all(|byte| byte == 0x15),
            "{cleared:?}"
        );
        cx.update(|window, cx| {
            assert_eq!(
                input.read(cx).note_text(window, cx).as_deref(),
                Some("The text in Claude's input row is in the history. Up brings it back.")
            )
        });
        show(&prompt(IDLE_FOOTER), &terminal, &mut cx);
        pass(Duration::from_secs(1), &mut cx);
        assert_eq!(sent(&terminal, &mut cx), ["say only NEXT7 "]);
        show(&holds("say only NEXT7"), &terminal, &mut cx);
        assert_eq!(sent(&terminal, &mut cx), ["\r"]);
        input.read_with(&cx, |input, _| {
            assert!(input.sent.contains(&"[Image #1] /tmp/nope.png".to_string()))
        });
    }

    /// The screen the box took for Claude's answer was one from before
    /// the paste, and the message before is in Claude's input row after
    /// all: the next message, pasted without its Enter, shows behind it,
    /// and gets no Enter. With its Enter in the same write, Claude got
    /// "[Image #1] /…/nope-de1.png say only LK0a" as one message, over
    /// 150 ms and 200 kbit/s with the link's queue filled (`lagkept.py`,
    /// 2026-11-24). It stays in the row, and the bottom row says so.
    #[gpui::test]
    async fn a_message_that_shows_behind_other_text_gets_no_enter(cx: &mut TestAppContext) {
        let (input, terminal, _view, mut cx) = open_box(cx).await;
        show(&prompt(IDLE_FOOTER), &terminal, &mut cx);
        cx.simulate_input("/tmp/a.png /tmp/nope.png");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert_eq!(sent(&terminal, &mut cx), ["/tmp/a.png /tmp/nope.png ", "\r"]);
        cx.simulate_input("say only NEXT12");
        cx.simulate_keystrokes("enter");
        pass(Duration::from_secs(16), &mut cx);
        assert_eq!(sent(&terminal, &mut cx), ["\x0c"]);
        // Output that was on its way: the row as empty as before.
        draw(&prompt(IDLE_FOOTER), &terminal, &mut cx);
        pass(Duration::from_secs(1), &mut cx);
        assert_eq!(sent(&terminal, &mut cx), ["say only NEXT12 "]);
        usage::take();
        show(&holds("[Image #1] /tmp/nope.png say only NEXT12"), &terminal, &mut cx);
        let still_there = |cx: &mut VisualTestContext| {
            cx.update(|window, cx| {
                assert_eq!(
                    input.read(cx).note_text(window, cx).as_deref(),
                    Some("Your message is still in Claude's input row")
                )
            })
        };
        // The bottom row says so with that screen, and goes on saying it.
        still_there(&mut cx);
        pass(Duration::from_secs(8), &mut cx);
        assert!(sent(&terminal, &mut cx).is_empty());
        assert!(enters_again().is_empty());
        still_there(&mut cx);
    }

    /// The same with text behind the message, as what another terminal
    /// types within a moment of the paste: "say only VI1 zzz" in Claude's
    /// input row counted as other text. The box was empty, the bottom row
    /// said nothing for 3 to 5 s and then "Text waits in Claude's input",
    /// and Enter in the empty box sent the message with the typed text
    /// behind it, 2 tries of 4 (a review, 2026-11-24).
    #[gpui::test]
    async fn a_message_without_its_enter_and_text_behind_it_is_told_at_once(
        cx: &mut TestAppContext,
    ) {
        let (input, terminal, _view, mut cx) = open_box(cx).await;
        show(&prompt(IDLE_FOOTER), &terminal, &mut cx);
        cx.simulate_input("say only SLOW7");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert_eq!(sent(&terminal, &mut cx), ["say only SLOW7 ", "\r"]);
        cx.simulate_input("say only NEXT13");
        cx.simulate_keystrokes("enter");
        pass(Duration::from_secs(16), &mut cx);
        assert_eq!(sent(&terminal, &mut cx), ["\x0c"]);
        draw(&prompt(IDLE_FOOTER), &terminal, &mut cx);
        pass(Duration::from_secs(1), &mut cx);
        assert_eq!(sent(&terminal, &mut cx), ["say only NEXT13 "]);
        usage::take();
        show(&holds("say only NEXT13 zzz"), &terminal, &mut cx);
        let still_there = |cx: &mut VisualTestContext| {
            cx.update(|window, cx| {
                assert_eq!(
                    input.read(cx).note_text(window, cx).as_deref(),
                    Some("Your message is still in Claude's input row")
                )
            })
        };
        still_there(&mut cx);
        pass(Duration::from_secs(8), &mut cx);
        assert!(sent(&terminal, &mut cx).is_empty());
        assert!(enters_again().is_empty());
        still_there(&mut cx);
        // The message behind it waits for that row, and writes no key.
        cx.simulate_input("say only NEXT14");
        cx.simulate_keystrokes("enter");
        pass(Duration::from_secs(5), &mut cx);
        assert!(sent(&terminal, &mut cx).is_empty());
    }

    /// A message let go behind a paste no screen had shown comes back
    /// before it is pasted, as when the text in Claude's input row doesn't
    /// go away: nothing of that stays for a later message, which goes
    /// with its Enter. The box kept "the next message goes without its
    /// Enter" until some message was pasted, whichever (a review,
    /// 2026-11-24).
    #[gpui::test]
    async fn a_message_that_came_back_leaves_the_next_one_its_enter(cx: &mut TestAppContext) {
        let (input, terminal, _view, mut cx) = open_box(cx).await;
        show(&prompt(IDLE_FOOTER), &terminal, &mut cx);
        cx.simulate_input("say only SLOW8");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert_eq!(sent(&terminal, &mut cx), ["say only SLOW8 ", "\r"]);
        cx.simulate_input("say only NEXT15");
        cx.simulate_keystrokes("enter");
        pass(Duration::from_secs(16), &mut cx);
        assert_eq!(sent(&terminal, &mut cx), ["\x0c"]);
        // Other text, which stays whatever the box writes.
        draw(&holds("[Image #1] /tmp/nope.png"), &terminal, &mut cx);
        pass(Duration::from_secs(12), &mut cx);
        let cleared = sent(&terminal, &mut cx);
        assert!(
            !cleared.is_empty() && cleared.concat().bytes().all(|byte| byte == 0x15),
            "{cleared:?}"
        );
        input.read_with(&cx, |input, cx| {
            assert_eq!(input.message_editor.read(cx).text(cx), "say only NEXT15");
            assert!(input.sending.is_none());
        });
        // The row is empty at last, and the message goes when sent again.
        show(&prompt(IDLE_FOOTER), &terminal, &mut cx);
        cx.simulate_keystrokes("enter");
        pass(Duration::from_secs(1), &mut cx);
        assert_eq!(sent(&terminal, &mut cx), ["say only NEXT15 ", "\r"]);
    }

    /// While the terminal still draws after the box asked, what it shows
    /// next can be the message before: the next one waits, and goes once
    /// the screen is at rest with the row empty. The box asks once.
    #[gpui::test]
    async fn the_next_message_waits_while_the_terminal_still_draws(cx: &mut TestAppContext) {
        let (input, terminal, _view, mut cx) = open_box(cx).await;
        show(&prompt(IDLE_FOOTER), &terminal, &mut cx);
        cx.simulate_input("say only SLOW4");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert_eq!(sent(&terminal, &mut cx), ["say only SLOW4 ", "\r"]);
        cx.simulate_input("say only NEXT9");
        cx.simulate_keystrokes("enter");
        pass(Duration::from_secs(16), &mut cx);
        assert_eq!(sent(&terminal, &mut cx), ["\x0c"]);
        for _ in 0..60 {
            draw(&prompt(IDLE_FOOTER), &terminal, &mut cx);
            pass(Duration::from_millis(300), &mut cx);
        }
        assert!(sent(&terminal, &mut cx).is_empty());
        input.read_with(&cx, |input, _| {
            assert!(input.sending.is_some() && input.pasted_unshown)
        });
        pass(Duration::from_secs(1), &mut cx);
        assert_eq!(sent(&terminal, &mut cx), ["say only NEXT9 "]);
    }

    /// On a screen the box can't read, Ctrl+L is not written: Claude Code
    /// draws nothing for it at its panels and lists, and the box asks
    /// only where its own picture is Claude's input row. The message
    /// comes back as at any screen that isn't the input row.
    #[gpui::test]
    async fn the_box_asks_for_no_screen_where_it_sees_no_input_row(cx: &mut TestAppContext) {
        let (input, terminal, _view, mut cx) = open_box(cx).await;
        show(&prompt(IDLE_FOOTER), &terminal, &mut cx);
        cx.simulate_input("say only SLOW6");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert_eq!(sent(&terminal, &mut cx), ["say only SLOW6 ", "\r"]);
        cx.simulate_input("say only NEXT10");
        cx.simulate_keystrokes("enter");
        show("  Something of Claude's\n\n   that the box\n\n  has no name for\n", &terminal, &mut cx);
        pass(Duration::from_secs(25), &mut cx);
        assert!(sent(&terminal, &mut cx).is_empty());
        input.read_with(&cx, |input, cx| {
            assert_eq!(input.message_editor.read(cx).text(cx), "say only NEXT10");
            assert!(input.sending.is_none());
        });
    }

    /// While Claude's input row shows a part of the message before, that
    /// message may still be coming in, and the next one waits for it and
    /// says so. For some hours on 2026-11-23 it went on 10 s after the
    /// box stopped waiting for a sign: behind a message of 120 lines at
    /// 250 ms and 80 kbit/s it took the half of that message in the row
    /// for someone else's text and came back with "Claude's input row
    /// holds more text than it shows" (a review, 2026-11-24). The box
    /// asks for a screen here too, and a part that grows after that
    /// keeps the message waiting.
    #[gpui::test]
    async fn the_next_message_waits_while_the_one_before_is_still_coming_in(
        cx: &mut TestAppContext,
    ) {
        let (input, terminal, _view, mut cx) = open_box(cx).await;
        show(&prompt(IDLE_FOOTER), &terminal, &mut cx);
        cx.simulate_input("say only PART3 and then PART4 and PART5");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert_eq!(sent(&terminal, &mut cx), ["say only PART3 and then PART4 and PART5 ", "\r"]);
        cx.simulate_input("say only NEXT8");
        cx.simulate_keystrokes("enter");
        show(&holds("say only PART3"), &terminal, &mut cx);
        pass(Duration::from_secs(16), &mut cx);
        assert_eq!(sent(&terminal, &mut cx), ["\x0c"]);
        // It grows, 4 s apart: no end of the wait.
        for part in ["say only PART3 and", "say only PART3 and then", "say only PART3 and then PART4"] {
            draw(&holds(part), &terminal, &mut cx);
            pass(Duration::from_secs(4), &mut cx);
        }
        assert!(sent(&terminal, &mut cx).is_empty());
        input.read_with(&cx, |input, _| assert!(input.sending.is_some()));
        cx.update(|window, cx| {
            assert_eq!(
                input.read(cx).note_text(window, cx).as_deref(),
                Some("Sends after the message before it")
            )
        });
        // All of it, and then Claude at work on it: the next one goes.
        show(&holds("say only PART3 and then PART4 and PART5"), &terminal, &mut cx);
        pass(Duration::from_secs(1), &mut cx);
        assert!(sent(&terminal, &mut cx).is_empty());
        show(&works_on("say only PART3 and then PART4 and PART5"), &terminal, &mut cx);
        pass(Duration::from_millis(500), &mut cx);
        assert_eq!(sent(&terminal, &mut cx), ["say only NEXT8 ", "\r"]);
    }

    /// A part of the message before that stands unchanged for 5 s after
    /// the box asked for Claude's screen is text that stays: it goes into
    /// the box's history, and the next message goes. On 2026-11-24 the
    /// word "alpha", a part of the path in the message before, typed into
    /// the emptied row from another terminal, held the next message for
    /// 90 s with "Sends after the message before it" and no end (a
    /// review that day).
    #[gpui::test]
    async fn a_part_of_the_message_before_that_stays_is_taken_as_other_text(
        cx: &mut TestAppContext,
    ) {
        let (input, terminal, _view, mut cx) = open_box(cx).await;
        show(&prompt(IDLE_FOOTER), &terminal, &mut cx);
        cx.simulate_input("look into the folder alpha for PART6");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert_eq!(sent(&terminal, &mut cx), ["look into the folder alpha for PART6 ", "\r"]);
        cx.simulate_input("say only NEXT11");
        cx.simulate_keystrokes("enter");
        show(&holds("alpha"), &terminal, &mut cx);
        pass(Duration::from_secs(16), &mut cx);
        assert_eq!(sent(&terminal, &mut cx), ["\x0c"]);
        usage::take();
        draw(&holds("alpha"), &terminal, &mut cx);
        pass(Duration::from_secs(3), &mut cx);
        assert!(sent(&terminal, &mut cx).is_empty());
        cx.update(|window, cx| {
            assert_eq!(
                input.read(cx).note_text(window, cx).as_deref(),
                Some("Sends after the message before it")
            )
        });
        pass(Duration::from_secs(3), &mut cx);
        let cleared = sent(&terminal, &mut cx);
        assert!(
            !cleared.is_empty() && cleared.concat().bytes().all(|byte| byte == 0x15),
            "{cleared:?}"
        );
        assert_eq!(screens_asked(), ["part-of-it"]);
        show(&prompt(IDLE_FOOTER), &terminal, &mut cx);
        pass(Duration::from_secs(1), &mut cx);
        assert_eq!(sent(&terminal, &mut cx), ["say only NEXT11 "]);
        show(&holds("say only NEXT11"), &terminal, &mut cx);
        assert_eq!(sent(&terminal, &mut cx), ["\r"]);
        input.read_with(&cx, |input, _| assert!(input.sent.contains(&"alpha".to_string())));
    }

    /// The owner's message of 2026-11-23, two pasted images and a line of
    /// text: no paste of it holds an image file's name whole, it goes
    /// with one Enter, and the box presses no second one however long
    /// the row shows it.
    #[gpui::test]
    async fn a_message_with_images_goes_with_one_enter(cx: &mut TestAppContext) {
        let (input, terminal, _view, mut cx) = open_box(cx).await;
        show(&prompt(IDLE_FOOTER), &terminal, &mut cx);
        let first = "hacker： @/tmp/zed-uploads-1000/image-1795429239742-0.png ";
        let second = "normal usage: @/tmp/zed-uploads-1000/image-1795429239789-1.png ";
        let last = "add these images to that";
        let message = format!("{first}\n{second}\n\n{last}");
        usage::take();
        input
            .update_in(&mut cx, |input, window, cx| input.send_text(&message, window, cx))
            .unwrap();
        pass(Duration::from_millis(500), &mut cx);
        // The terminal writes a line break of a paste as "\r".
        assert_eq!(
            sent(&terminal, &mut cx),
            [
                "hacker： @/tmp/zed-uploads-1000/image-1795429239742-0.p",
                "ng \rnormal usage: @/tmp/zed-uploads-1000/image-1795429239789-1.p",
                "ng \r",
                "\radd these images to that ",
                "\r"
            ]
        );
        show(
            &format!("● Done.\n{RULE}\n❯ {first}\n  {second}\n\n  {last}\n{RULE}\n  {IDLE_FOOTER}\n"),
            &terminal,
            &mut cx,
        );
        pass(Duration::from_secs(4), &mut cx);
        assert!(sent(&terminal, &mut cx).is_empty());
        assert!(enters_again().is_empty());
        show(&works_on(last), &terminal, &mut cx);
        input.read_with(&cx, |input, _| {
            assert!(!input.pasted_unconfirmed && !input.pasted_unshown)
        });
        // The messages that named an image at their end and got a second
        // Enter until 2026-11-23, and the two that are no paths, which
        // got it until 2026-11-24.
        show(&prompt(IDLE_FOOTER), &terminal, &mut cx);
        for message in [
            "look at @review-img4.png",
            "look at review-img4.png",
            "review-img4.png",
            "看这个文件a.png",
        ] {
            cx.simulate_input(message);
            cx.simulate_keystrokes("enter");
            cx.run_until_parked();
            assert_eq!(sent(&terminal, &mut cx).concat(), format!("{message} \r"));
            show(&holds(message), &terminal, &mut cx);
            pass(Duration::from_secs(3), &mut cx);
            assert!(sent(&terminal, &mut cx).is_empty(), "{message}");
            assert!(enters_again().is_empty());
            show(&took(message), &terminal, &mut cx);
        }
    }

    /// What the owner's tab did on 2026-11-23: Claude's input row held
    /// the message with its last line first, which the box doesn't know
    /// as its message. Once the box stopped waiting for a sign, the
    /// bottom row says that text waits in Claude's input, with Ctrl+G to
    /// see it, and the next message takes that text out and goes. Until
    /// that day the row said "Sent, Claude hasn't shown it yet" and the
    /// box looked on, and every message after it came back.
    #[gpui::test]
    async fn a_row_with_other_text_than_the_message_ends_the_wait_for_it(
        cx: &mut TestAppContext,
    ) {
        let (input, terminal, _view, mut cx) = open_box(cx).await;
        show(&prompt(IDLE_FOOTER), &terminal, &mut cx);
        input
            .update_in(&mut cx, |input, window, cx| {
                input.send_text("first line of ORDER1\nlast line of ORDER1", window, cx)
            })
            .unwrap();
        pass(Duration::from_millis(500), &mut cx);
        assert_eq!(
            sent(&terminal, &mut cx),
            ["first line of ORDER1\rlast line of ORDER1 ", "\r"]
        );
        let swapped = format!(
            "● Done.\n{RULE}\n❯ last line of ORDER1 first line of ORDER1\n{RULE}\n  {IDLE_FOOTER}\n"
        );
        show(&swapped, &terminal, &mut cx);
        // While the box waits for a sign of its message it says nothing.
        pass(Duration::from_secs(3), &mut cx);
        cx.update(|window, cx| assert_eq!(input.read(cx).note_text(window, cx), None));
        input.read_with(&cx, |input, _| assert!(input.pasted_unshown));
        pass(Duration::from_secs(2), &mut cx);
        input.read_with(&cx, |input, _| {
            assert!(!input.pasted_unconfirmed && !input.pasted_unshown)
        });
        // The note waits 3 s from the send by the wall clock, which the
        // test doesn't.
        input.update(&mut cx, |input, _| input.submitted_at = None);
        cx.update(|window, cx| {
            assert_eq!(
                input.read(cx).note_text(window, cx).as_deref(),
                Some("Text waits in Claude's input")
            )
        });
        assert!(sent(&terminal, &mut cx).is_empty());
        cx.simulate_input("say only NEXT7");
        cx.simulate_keystrokes("enter");
        pass(Duration::from_secs(1), &mut cx);
        let cleared = sent(&terminal, &mut cx);
        assert!(
            !cleared.is_empty() && cleared.concat().bytes().all(|byte| byte == 0x15),
            "{cleared:?}"
        );
        show(&prompt(IDLE_FOOTER), &terminal, &mut cx);
        pass(Duration::from_secs(1), &mut cx);
        assert_eq!(sent(&terminal, &mut cx), ["say only NEXT7 ", "\r"]);
        input.read_with(&cx, |input, _| {
            assert!(
                input.sent.contains(&"last line of ORDER1 first line of ORDER1".to_string()),
                "{:?}",
                input.sent
            )
        });
    }

    /// A part of the message in the row is the message still coming in,
    /// as over a slow link (120 lines were not all there 5 s after they
    /// went, at 250 ms and 80 kbit/s): the box goes on looking, and the
    /// next message waits.
    #[gpui::test]
    async fn a_row_with_a_part_of_the_message_doesnt_end_the_wait_for_it(
        cx: &mut TestAppContext,
    ) {
        let (input, terminal, _view, mut cx) = open_box(cx).await;
        show(&prompt(IDLE_FOOTER), &terminal, &mut cx);
        cx.simulate_input("say only PART1 and then PART2");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert_eq!(sent(&terminal, &mut cx), ["say only PART1 and then PART2 ", "\r"]);
        show(&holds("say only PART1 and"), &terminal, &mut cx);
        pass(Duration::from_secs(8), &mut cx);
        input.read_with(&cx, |input, _| assert!(input.pasted_unshown));
        show(&holds("say only PART1 and then PART2"), &terminal, &mut cx);
        pass(Duration::from_secs(1), &mut cx);
        input.read_with(&cx, |input, _| assert!(!input.pasted_unshown));
        cx.update(|window, cx| {
            assert_eq!(
                input.read(cx).note_text(window, cx).as_deref(),
                Some("Your message is still in Claude's input row")
            )
        });
        assert!(sent(&terminal, &mut cx).is_empty());
    }

    fn pass(time: Duration, cx: &mut VisualTestContext) {
        for _ in 0..time.as_millis() / 100 {
            cx.executor().advance_clock(Duration::from_millis(100));
            cx.run_until_parked();
        }
    }

    const IDLE_FOOTER: &str = "⏵⏵ bypass permissions on (shift+tab to cycle)";

    /// Claude's idle screen with `row` in its input row.
    fn holds(row: &str) -> String {
        format!("● Done.\n{RULE}\n❯ {row}\n{RULE}\n  {IDLE_FOOTER}\n")
    }

    /// Claude at work on `message`, its input row empty.
    fn works_on(message: &str) -> String {
        format!(
            "❯ {message}\n✻ Flowing… (3s · thinking)\n{RULE}\n❯ \n{RULE}\n  ⏵⏵ bypass permissions on · esc to interrupt\n"
        )
    }

    /// Over a link with 150 ms of delay and 200 kbit/s (netem), Claude
    /// took a message of 120 lines 0.43 s after it went, but the screen
    /// here showed the paste's echo in Claude's input row and then nothing
    /// for seconds: the rest of Claude's output was still on its way. The
    /// box took the silence for a screen at rest, pressed Enter again
    /// after 0.8 s and took the message back 3 s later; the next message
    /// went joined to it, so Claude got the long one twice (2 runs of 10,
    /// 2026-11-22).
    #[gpui::test]
    async fn a_message_claude_took_stays_out_of_the_box_over_a_gap_in_the_output(
        cx: &mut TestAppContext,
    ) {
        let (input, terminal, _view, mut cx) = open_box(cx).await;
        show(&prompt(IDLE_FOOTER), &terminal, &mut cx);
        cx.simulate_input("say only GAP1");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert_eq!(sent(&terminal, &mut cx), ["say only GAP1 ", "\r"]);
        // The paste's echo, and then nothing for 4 s.
        show(&holds("say only GAP1"), &terminal, &mut cx);
        pass(Duration::from_secs(4), &mut cx);
        // No Enter, no clearing of Claude's input row, nothing in the box.
        assert!(sent(&terminal, &mut cx).is_empty());
        input.read_with(&cx, |input, cx| {
            assert_eq!(input.message_editor.read(cx).text(cx), "");
            assert!(input.sending.is_none());
        });
        cx.update(|window, cx| assert_eq!(input.read(cx).note_text(window, cx), None));
        // The rest comes: Claude at work on the message.
        show(&works_on("say only GAP1"), &terminal, &mut cx);
        assert!(sent(&terminal, &mut cx).is_empty());
        input.read_with(&cx, |input, cx| {
            assert_eq!(input.message_editor.read(cx).text(cx), "");
            assert!(!input.pasted_unconfirmed);
        });
    }

    /// The same when the gap lasts longer than the box waits: the note
    /// shows while the row shows the message, and goes with the screen
    /// that shows Claude at work on it. Nothing else happens.
    #[gpui::test]
    async fn the_note_of_a_message_still_in_claudes_input_row_goes_with_the_row(
        cx: &mut TestAppContext,
    ) {
        let (input, terminal, _view, mut cx) = open_box(cx).await;
        show(&prompt(IDLE_FOOTER), &terminal, &mut cx);
        cx.simulate_input("say only GAP2");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert_eq!(sent(&terminal, &mut cx), ["say only GAP2 ", "\r"]);
        show(&holds("say only GAP2"), &terminal, &mut cx);
        pass(Duration::from_secs(6), &mut cx);
        cx.update(|window, cx| {
            assert_eq!(
                input.read(cx).note_text(window, cx).as_deref(),
                Some("Your message is still in Claude's input row")
            )
        });
        // With the first screen that shows the row without it.
        draw(&works_on("say only GAP2"), &terminal, &mut cx);
        cx.update(|window, cx| assert_eq!(input.read(cx).note_text(window, cx), None));
        pass(Duration::from_millis(600), &mut cx);
        assert!(sent(&terminal, &mut cx).is_empty());
        input.read_with(&cx, |input, cx| {
            assert_eq!(input.message_editor.read(cx).text(cx), "")
        });
    }

    /// A message of nothing but image files' paths stays in Claude's
    /// input row, as Claude drops its Enter while it reads the files:
    /// Enter goes once more as soon as a screen shows the message whole
    /// in the row and is at rest. For a day up to 2026-11-23 it went only
    /// after the screen had shown "Pasting…", which the box never read
    /// for "./review-img4.png", "~/review-img4.png", "review-img4.png",
    /// "@review-img4.png", "look at @review-img4.png" and "look at
    /// review-img4.png": none of the six was sent, on a good link, and
    /// the box said "Your message is still in Claude's input row" 5.1 s
    /// later (a review in a real Zed). The last four of them go with
    /// their first Enter since that day or the next, see
    /// `a_message_with_images_goes_with_one_enter`.
    #[gpui::test]
    async fn a_message_of_image_paths_alone_gets_its_second_enter(cx: &mut TestAppContext) {
        let (input, terminal, _view, mut cx) = open_box(cx).await;
        show(&prompt(IDLE_FOOTER), &terminal, &mut cx);
        for message in ["./review-img4.png", "/tmp/my shot 4.png", "~/review-img4.png ./b.JPG"] {
            cx.simulate_input(message);
            cx.simulate_keystrokes("enter");
            cx.run_until_parked();
            assert_eq!(sent(&terminal, &mut cx), [&format!("{message} "), "\r"]);
            // The echo, and the screen at rest.
            usage::take();
            show(&holds(message), &terminal, &mut cx);
            assert_eq!(sent(&terminal, &mut cx), ["\r"], "{message}");
            assert_eq!(enters_again(), [("names-images".to_string(), "message".to_string(), false)]);
            // Once only, also when the row goes on showing it.
            pass(Duration::from_secs(3), &mut cx);
            assert!(sent(&terminal, &mut cx).is_empty());
            show(&took(message), &terminal, &mut cx);
            input.read_with(&cx, |input, cx| {
                assert_eq!(input.message_editor.read(cx).text(cx), "");
                assert!(!input.pasted_unconfirmed);
            });
        }
    }

    /// The same for a path Claude turns into "[Image #1]" in its input
    /// row, as it does for an image file's whole path alone, and for a
    /// message whose echo comes later than the box waits for a sign.
    #[gpui::test]
    async fn an_image_claude_shows_as_an_image_gets_its_second_enter(cx: &mut TestAppContext) {
        let (input, terminal, _view, mut cx) = open_box(cx).await;
        show(&prompt(IDLE_FOOTER), &terminal, &mut cx);
        cx.simulate_input("/tmp/a.png");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert_eq!(sent(&terminal, &mut cx), ["/tmp/a.png ", "\r"]);
        pass(Duration::from_secs(6), &mut cx);
        assert!(sent(&terminal, &mut cx).is_empty());
        usage::take();
        show(&holds("[Image #1]"), &terminal, &mut cx);
        // By then the box looks twice a second.
        pass(Duration::from_secs(1), &mut cx);
        assert_eq!(sent(&terminal, &mut cx), ["\r"]);
        assert_eq!(enters_again(), [("names-images".to_string(), "images".to_string(), true)]);
        cx.update(|window, cx| {
            assert_eq!(
                input.read(cx).note_text(window, cx).as_deref(),
                Some("Your message is still in Claude's input row")
            )
        });
        draw(&works_on("[Image #1]"), &terminal, &mut cx);
        pass(Duration::from_secs(1), &mut cx);
        assert!(sent(&terminal, &mut cx).is_empty());
        cx.update(|window, cx| assert_eq!(input.read(cx).note_text(window, cx), None));
    }

    /// No second Enter for a message Claude takes with the first one,
    /// though an image's name stands at its end: on a screen that lags
    /// it would land on whatever Claude shows by then.
    #[gpui::test]
    async fn a_message_claude_takes_gets_no_second_enter(cx: &mut TestAppContext) {
        let (_input, terminal, _view, mut cx) = open_box(cx).await;
        show(&prompt(IDLE_FOOTER), &terminal, &mut cx);
        for message in ["look at /tmp/a.png", "look at a.bmp", "look at a.png and say only F1"] {
            cx.simulate_input(message);
            cx.simulate_keystrokes("enter");
            cx.run_until_parked();
            assert_eq!(sent(&terminal, &mut cx).concat(), format!("{message} \r"));
            show(&holds(message), &terminal, &mut cx);
            pass(Duration::from_secs(3), &mut cx);
            assert!(sent(&terminal, &mut cx).is_empty(), "{message}");
            show(&took(message), &terminal, &mut cx);
        }
    }

    /// The messages of nothing but image files' paths, which go with
    /// their names whole and get a second Enter: also a lone path with
    /// blanks in its name, which went as text for some hours on
    /// 2026-11-23 where the build before attached the image (5 forms in a
    /// review, 2026-11-24). The others Claude Code 2.1.330 kept in its
    /// input row as well, in a terminal outside Zed (2026-11-23), or took
    /// with the first Enter (from "look at /tmp/alpha/pimg.png" on): none
    /// of them reaches it with an image file's name whole any more. A
    /// name that doesn't begin as a path is among them, as a sentence
    /// without blanks that ends with one.
    #[test]
    fn these_messages_are_image_paths_alone() {
        for paths in [
            "./pimg.png ",
            "~/pimg.png ",
            "../shots/pimg.JPG ",
            "/tmp/alpha/pimg.png ",
            "\"/tmp/alpha/pimg.jpeg\" ",
            "'/tmp/alpha/pimg.jpeg' ",
            "/tmp/zed-uploads-1000/image-1795317569558-0.png /tmp/alpha/pimg2.png ",
            "/tmp/alpha/pimg.png \"/tmp/alpha/my shot.png\" ",
            "./a.gif\n./b.webp ",
            "\"/tmp/alpha/my shot.png\" ",
            "/tmp/alpha/my\\ shot.png ",
            "/tmp/alpha/my shot.png ",
            "/tmp/alpha/Screenshot 2026-11-23 at 19.20.39.png ",
            "/tmp/alpha/Screenshot\\ 2026-11-23\\ at\\ 19.20.39.png ",
        ] {
            assert!(names_images(paths), "{paths}");
        }
        for other in [
            "pimg.png ",
            "pimg.JPG ",
            "看这个文件a.png ",
            "看这个@/tmp/alpha/a.png ",
            "看这个文件 /tmp/alpha/a.png ",
            "@pimg.png ",
            "look at @pimg.png ",
            "look at pimg.png ",
            "see ~/pimg.png ",
            "look at pimg.JPG ",
            "compare pimg.png pimg2.png ",
            "\"my pimg.png\" ",
            "my\\ pimg.png ",
            "what is this @/tmp/zed-uploads-1000/image-1795317569558-0.png ",
            "@/tmp/zed-uploads-1000/image-1795317569558-0.png ",
            "\"@/tmp/alpha/pimg.png\" ",
            "/tmp/alpha/pimg.png @/tmp/alpha/pimg2.png ",
            "/tmp/alpha/pimg.png C:\\pimg2.png ",
            "/review shot.png ",
            "/review /tmp/alpha/shot.png ",
            "line one\nlook at pimg.png ",
            "look at /tmp/alpha/pimg.png ",
            "say only UP1 /tmp/zed-uploads-1000/image-1795317569558-0.png ",
            "look at \"/tmp/alpha/my pimg.png\" ",
            "look at ./pimg.png and say only F1 ",
            "./pimg.png. ",
            "./pimg.txt ",
            "/tmp/alpha/pimg.bmp ",
            "./pimg.tiff ",
            "./pimg.svg ",
            "./pimg.pdf ",
            "say only T0 ",
            " ",
        ] {
            assert!(!names_images(other), "{other}");
        }
        assert_eq!(
            path_parts("a /b \"/c d\" '/e' C:\\f g/h //i"),
            ["a", "/b", "\"/c d\"", "'/e'", "C:\\f g/h", "//i"]
        );
        assert!(shows_only_images("[Image#1]"));
        assert!(shows_only_images("[Image#1][Image#12]"));
        for other in ["", "[Image#]", "[Image#1]x", "lookat[Image#1]", "[Image#1"] {
            assert!(!shows_only_images(other), "{other}");
        }
    }

    const PANEL: &str = "  Effort\n\n   low     medium     high\n\n  ←/→ to adjust · Enter to save · Esc to cancel\n";

    /// Sends `command` from the box and lets its keys go: the paste,
    /// Escape and Enter.
    fn send_command(command: &str, terminal: &Entity<Terminal>, cx: &mut VisualTestContext) {
        cx.simulate_input(command);
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        cx.executor().advance_clock(MENU_KEY_GAP * 3);
        cx.run_until_parked();
        assert_eq!(sent(terminal, cx), [command, "\x1b", "\r"]);
    }

    /// A command's panel can come with no frame that shows the command in
    /// Claude's input row, and covers the row: after Escape and the empty
    /// row, the next command goes at once, and so does a message behind
    /// it. A regression run on a busy machine once left "/effort" unsent
    /// behind "/model" (2026-11-23); this is not how.
    #[gpui::test]
    async fn a_command_and_a_message_go_at_once_behind_a_command_no_screen_showed(
        cx: &mut TestAppContext,
    ) {
        let (input, terminal, _view, mut cx) = open_box(cx).await;
        show(&prompt(IDLE_FOOTER), &terminal, &mut cx);
        for command in ["/model", "/effort"] {
            send_command(command, &terminal, &mut cx);
            show(PANEL, &terminal, &mut cx);
            pass(Duration::from_millis(1500), &mut cx);
            sent(&terminal, &mut cx);
            // Escape closes the panel, the row is empty again, and you
            // are back in the box.
            show(&prompt(IDLE_FOOTER), &terminal, &mut cx);
            cx.update(|window, cx| {
                input
                    .read(cx)
                    .message_editor
                    .focus_handle(cx)
                    .focus(window, cx)
            });
            cx.run_until_parked();
            pass(Duration::from_secs(1), &mut cx);
            sent(&terminal, &mut cx);
        }
        cx.simulate_input("say only A1");
        cx.simulate_keystrokes("enter");
        pass(Duration::from_millis(500), &mut cx);
        assert_eq!(sent(&terminal, &mut cx), ["say only A1 ", "\r"]);
    }

    /// Escape and Enter that reach Claude in one piece are a line break
    /// for it (Alt+Enter): the command stays in its input row with an
    /// empty line under it, and Enter once more runs it (Claude Code
    /// 2.1.330 in a terminal outside Zed, 2026-11-23). The box presses it
    /// for that row once the screen is at rest; for a day up to
    /// 2026-11-23 it pressed no second Enter for a command, the next one
    /// came back with "Claude hasn't taken the command before it yet", and
    /// on a machine with six test windows at work "/effort" stayed unsent
    /// behind "/model", once.
    #[gpui::test]
    async fn a_command_claude_read_a_line_break_for_gets_its_enter(cx: &mut TestAppContext) {
        let (input, terminal, _view, mut cx) = open_box(cx).await;
        show(&prompt(IDLE_FOOTER), &terminal, &mut cx);
        send_command("/effort", &terminal, &mut cx);
        // The command alone in the row is no reason, however long.
        show(&holds("/effort"), &terminal, &mut cx);
        pass(Duration::from_secs(3), &mut cx);
        assert!(sent(&terminal, &mut cx).is_empty());
        draw(
            &format!("● Done.\n{RULE}\n❯ /effort\n\n{RULE}\n  {IDLE_FOOTER}\n"),
            &terminal,
            &mut cx,
        );
        // Not for a frame that may be on its way to another.
        pass(Duration::from_millis(200), &mut cx);
        assert!(sent(&terminal, &mut cx).is_empty());
        usage::take();
        pass(Duration::from_millis(300), &mut cx);
        assert_eq!(sent(&terminal, &mut cx), ["\r"]);
        assert_eq!(
            enters_again(),
            [("line-break".to_string(), "command-and-empty-line".to_string(), false)]
        );
        // Once.
        pass(Duration::from_secs(2), &mut cx);
        assert!(sent(&terminal, &mut cx).is_empty());
        show(PANEL, &terminal, &mut cx);
        show(&prompt(IDLE_FOOTER), &terminal, &mut cx);
        cx.simulate_input("say only A2");
        cx.simulate_keystrokes("enter");
        pass(Duration::from_secs(2), &mut cx);
        assert_eq!(sent(&terminal, &mut cx), ["say only A2 ", "\r"]);
        input.read_with(&cx, |input, cx| {
            assert_eq!(input.message_editor.read(cx).text(cx), "")
        });
    }

    /// A message can lead to a question at once, with no frame that shows
    /// the message in Claude's input row: where Claude was idle at the
    /// paste, the question is the sign that it took the message, and the
    /// next message goes as soon as the question is answered.
    #[gpui::test]
    async fn a_question_no_echo_came_before_shows_the_message_taken(cx: &mut TestAppContext) {
        let (input, terminal, _view, mut cx) = open_box(cx).await;
        show(&prompt(IDLE_FOOTER), &terminal, &mut cx);
        cx.simulate_input("pick red or blue");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert_eq!(sent(&terminal, &mut cx), ["pick red or blue ", "\r"]);
        show(QUESTION, &terminal, &mut cx);
        pass(Duration::from_millis(300), &mut cx);
        input.read_with(&cx, |input, _| {
            assert!(!input.pasted_unconfirmed && !input.pasted_unshown)
        });
        sent(&terminal, &mut cx);
        // Answered: Claude's input row again, with nothing of the
        // message on the screen.
        show(&prompt(IDLE_FOOTER), &terminal, &mut cx);
        cx.update(|window, cx| {
            input
                .read(cx)
                .message_editor
                .focus_handle(cx)
                .focus(window, cx)
        });
        cx.run_until_parked();
        pass(Duration::from_secs(1), &mut cx);
        sent(&terminal, &mut cx);
        cx.simulate_input("say only Q1");
        cx.simulate_keystrokes("enter");
        pass(Duration::from_millis(500), &mut cx);
        assert_eq!(sent(&terminal, &mut cx), ["say only Q1 ", "\r"]);
    }

    /// Claude drops the Enter that comes while it checks a pasted image's
    /// path: once the screen showed that check and the row still shows
    /// the message, Enter goes once more. Without the check on the
    /// screen it never does, see
    /// `a_message_claude_keeps_holds_the_next_one_back`.
    #[gpui::test]
    async fn enter_goes_again_after_claude_checked_an_images_path(cx: &mut TestAppContext) {
        let (input, terminal, _view, mut cx) = open_box(cx).await;
        show(&prompt(IDLE_FOOTER), &terminal, &mut cx);
        let message = "what is this /tmp/a.png";
        cx.simulate_input(message);
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert_eq!(sent(&terminal, &mut cx), ["what is this /tmp/a.p", "ng ", "\r"]);
        show(
            &format!("● Done.\n{RULE}\n❯ {message}\n{RULE}\n  Pasting…\n  {IDLE_FOOTER}\n"),
            &terminal,
            &mut cx,
        );
        pass(Duration::from_secs(2), &mut cx);
        // Not while the check shows.
        assert!(sent(&terminal, &mut cx).is_empty());
        usage::take();
        show(&holds(message), &terminal, &mut cx);
        pass(Duration::from_secs(1), &mut cx);
        assert_eq!(sent(&terminal, &mut cx), ["\r"]);
        assert_eq!(enters_again(), [("pasting-seen".to_string(), "message".to_string(), false)]);
        // Once only.
        pass(Duration::from_secs(3), &mut cx);
        assert!(sent(&terminal, &mut cx).is_empty());
        input.read_with(&cx, |input, cx| {
            assert_eq!(input.message_editor.read(cx).text(cx), "")
        });
    }

    /// The usage record's lines of the Enters the box pressed again since
    /// the test last asked: why, and what Claude's input row showed.
    fn enters_again() -> Vec<(String, String, bool)> {
        usage::take()
            .iter()
            .filter(|line| line["name"] == "enter-again")
            .map(|line| {
                assert!(line["after_ms"].is_u64() && line["quiet_ms"].as_u64() >= Some(300));
                (
                    line["why"].as_str().unwrap_or_default().to_string(),
                    line["row"].as_str().unwrap_or_default().to_string(),
                    line["late"] == true,
                )
            })
            .collect()
    }

    /// Draws `rows` as [`show`] does, without moving the clock on.
    fn draw(rows: &str, terminal: &Entity<Terminal>, cx: &mut VisualTestContext) {
        terminal.update(cx, |terminal, cx| {
            terminal.write_output(b"\x1b[2J\x1b[H", cx);
            terminal.write_output("\n".repeat(60).as_bytes(), cx);
            terminal.write_output(rows.trim_end().as_bytes(), cx);
        });
        cx.run_until_parked();
    }

    /// Over a connection whose screen lags behind the paste (netem with a
    /// rate limit, the review of 2026-11-21), the box took the screen from
    /// before its paste for Claude's answer, and when the paste's echo
    /// came and stood there for a second it took the message back into
    /// the box though Claude had it: Enter then sent it twice.
    #[gpui::test]
    async fn a_message_claude_took_stays_out_of_the_box_while_the_screen_lags(
        cx: &mut TestAppContext,
    ) {
        let (input, terminal, _view, mut cx) = open_box(cx).await;
        let footer = "⏵⏵ bypass permissions on (shift+tab to cycle)";
        let idle = prompt(footer);
        let holds = format!("● Done.\n{RULE}\n❯ say only DBL4\n{RULE}\n  {footer}\n");
        // The screen still shows the turn before at work as the message
        // goes, then that turn's end, both from before the paste.
        show(
            &format!(
                "✻ Flowing… (3s · thinking)\n{}",
                prompt("⏵⏵ bypass permissions on · esc to interrupt")
            ),
            &terminal,
            &mut cx,
        );
        cx.simulate_input("say only DBL4");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert_eq!(sent(&terminal, &mut cx), ["say only DBL4 ", "\r"]);
        draw(&idle, &terminal, &mut cx);
        cx.executor().advance_clock(Duration::from_millis(400));
        cx.run_until_parked();
        input.read_with(&cx, |input, _| assert!(input.pasted_unconfirmed));
        // The paste's echo comes, and stands there while the rest of
        // Claude's output trickles in behind it.
        for _ in 0..25 {
            draw(&holds, &terminal, &mut cx);
            cx.executor().advance_clock(Duration::from_millis(100));
            cx.run_until_parked();
        }
        assert!(sent(&terminal, &mut cx).is_empty());
        input.read_with(&cx, |input, cx| {
            assert_eq!(input.message_editor.read(cx).text(cx), "");
            assert!(input.pasted_unconfirmed);
        });
        // Claude has it: the conversation shows it.
        show(
            &format!("● Done.\n❯ say only DBL4\n● DBL4\n{RULE}\n❯ \n{RULE}\n  {footer}\n"),
            &terminal,
            &mut cx,
        );
        assert!(sent(&terminal, &mut cx).is_empty());
        input.read_with(&cx, |input, cx| {
            assert_eq!(input.message_editor.read(cx).text(cx), "");
            assert!(!input.pasted_unconfirmed);
        });
    }

    /// The same when the echo comes later than the box waits for a sign of
    /// its message: 2.6 s after one send the screen was idle and empty,
    /// at 3.2 s the input row showed the message, at 4.2 s the box had
    /// taken it (the review of 2026-11-21).
    #[gpui::test]
    async fn a_late_echo_of_a_message_is_not_taken_into_the_box(cx: &mut TestAppContext) {
        let (input, terminal, _view, mut cx) = open_box(cx).await;
        let footer = "⏵⏵ bypass permissions on (shift+tab to cycle)";
        let idle = prompt(footer);
        show(&idle, &terminal, &mut cx);
        cx.simulate_input("say only DBL1");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert_eq!(sent(&terminal, &mut cx), ["say only DBL1 ", "\r"]);
        for _ in 0..60 {
            cx.executor().advance_clock(Duration::from_millis(100));
            cx.run_until_parked();
        }
        input.read_with(&cx, |input, _| assert!(!input.pasted_unconfirmed));
        show(
            &format!("● Done.\n{RULE}\n❯ say only DBL1\n{RULE}\n  {footer}\n"),
            &terminal,
            &mut cx,
        );
        cx.executor().advance_clock(Duration::from_secs(3));
        cx.run_until_parked();
        assert!(sent(&terminal, &mut cx).is_empty());
        input.read_with(&cx, |input, cx| {
            assert_eq!(input.message_editor.read(cx).text(cx), "")
        });
    }

    /// With all packets lost for 8 s right after Enter, the box was empty
    /// and said nothing (the second review, 2026-11-22).
    #[gpui::test]
    async fn a_send_the_terminal_answers_nothing_to_says_so(cx: &mut TestAppContext) {
        let (input, terminal, _view, mut cx) = open_box(cx).await;
        let idle = prompt("⏵⏵ bypass permissions on (shift+tab to cycle)");
        show(&idle, &terminal, &mut cx);
        cx.simulate_input("say only STALL0");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert_eq!(sent(&terminal, &mut cx), ["say only STALL0 ", "\r"]);
        for _ in 0..40 {
            cx.executor().advance_clock(Duration::from_millis(100));
            cx.run_until_parked();
        }
        cx.update(|window, cx| assert_eq!(input.read(cx).note_text(window, cx), None));
        for _ in 0..15 {
            cx.executor().advance_clock(Duration::from_millis(100));
            cx.run_until_parked();
        }
        cx.update(|window, cx| {
            assert_eq!(
                input.read(cx).note_text(window, cx).as_deref(),
                Some("Sent, Claude hasn't shown it yet")
            )
        });
        assert!(sent(&terminal, &mut cx).is_empty());
        input.read_with(&cx, |input, cx| {
            assert_eq!(input.message_editor.read(cx).text(cx), "");
            assert!(!input.pasted_unconfirmed);
        });
        // The terminal draws again, without the message: it can still
        // be on its way.
        show(&idle, &terminal, &mut cx);
        cx.update(|window, cx| {
            assert_eq!(
                input.read(cx).note_text(window, cx).as_deref(),
                Some("Sent, Claude hasn't shown it yet")
            )
        });
        // The tab's connection was made anew, and Claude's screen is
        // without the message: it may be lost.
        input.update(&mut cx, |input, _| input.sent_unshown = Some(true));
        cx.update(|window, cx| {
            assert_eq!(
                input.read(cx).note_text(window, cx).as_deref(),
                Some("Claude hasn't shown your message")
            )
        });
        // Claude shows the message.
        show(&took("say only STALL0"), &terminal, &mut cx);
        cx.executor().advance_clock(Duration::from_secs(1));
        cx.run_until_parked();
        cx.update(|window, cx| assert_eq!(input.read(cx).note_text(window, cx), None));
    }

    /// With 150 ms each way the echo of a message Claude keeps comes a
    /// second after the paste: the screen until then is the empty input
    /// row from before, which counted as Claude having taken the message
    /// for some hours on 2026-11-21. The note comes all the same, 5 s
    /// after the paste, and no key goes meanwhile.
    #[gpui::test]
    async fn a_message_claude_keeps_is_told_over_a_slow_connection(cx: &mut TestAppContext) {
        let (input, terminal, _view, mut cx) = open_box(cx).await;
        show(&prompt(IDLE_FOOTER), &terminal, &mut cx);
        cx.simulate_input("say only KEEP2");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert_eq!(sent(&terminal, &mut cx), ["say only KEEP2 ", "\r"]);
        // The old screen for a second, then the echo.
        pass(Duration::from_secs(1), &mut cx);
        assert!(sent(&terminal, &mut cx).is_empty());
        show(&holds("say only KEEP2"), &terminal, &mut cx);
        pass(Duration::from_secs(5), &mut cx);
        assert!(sent(&terminal, &mut cx).is_empty());
        input.read_with(&cx, |input, cx| {
            assert_eq!(input.message_editor.read(cx).text(cx), "")
        });
        cx.update(|window, cx| {
            assert_eq!(
                input.read(cx).note_text(window, cx).as_deref(),
                Some("Your message is still in Claude's input row")
            )
        });
    }

    /// Until 2026-11-21 Up showed the box's copy of the message, and
    /// Claude's queue kept its own: changed and sent, both went.
    #[gpui::test]
    async fn up_in_the_empty_box_takes_claudes_queued_message_back(cx: &mut TestAppContext) {
        let (input, terminal, _view, mut cx) = open_box(cx).await;
        let footer = "⏵⏵ bypass permissions on · esc to interrupt";
        show(
            &format!("✻ Flowing… (3s · thinking)\n{}", prompt(footer)),
            &terminal,
            &mut cx,
        );
        cx.simulate_input("say only Q3");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert_eq!(sent(&terminal, &mut cx), ["say only Q3 ", "\r"]);
        show(
            &format!(
                "✻ Flowing… (3s · thinking)\n❯ say only Q3\n  ⎿ Queued\n{RULE}\n❯\u{a0}Press up to edit queued messages\n{RULE}\n  {footer}\n"
            ),
            &terminal,
            &mut cx,
        );
        cx.simulate_keystrokes("up");
        cx.run_until_parked();
        // Claude's own Up, which takes the message out of its queue.
        assert_eq!(sent(&terminal, &mut cx), ["\x1b[A"]);
        // Also where Claude shows no hint in its input row, by the row
        // under the queued messages.
        input.update(&mut cx, |input, _| input.took_queued_at = None);
        show(
            &format!(
                "✻ Flowing… (3s · thinking)\n❯ say only Q3\n  ⎿  Queued · ctrl+x ctrl+s to send now\n{RULE}\n❯\n{RULE}\n  {footer}\n"
            ),
            &terminal,
            &mut cx,
        );
        cx.simulate_keystrokes("up");
        cx.run_until_parked();
        assert_eq!(sent(&terminal, &mut cx), ["\x1b[A"]);
        input.read_with(&cx, |input, cx| {
            assert_eq!(input.message_editor.read(cx).text(cx), "")
        });
        show(
            &format!("✻ Flowing… (3s · thinking)\n{RULE}\n❯ say only Q3\n{RULE}\n  {footer}\n"),
            &terminal,
            &mut cx,
        );
        let keys = sent(&terminal, &mut cx);
        assert!(
            !keys.is_empty() && keys.concat().chars().all(|key| key == '\x15'),
            "{keys:?}"
        );
        input.read_with(&cx, |input, cx| {
            assert_eq!(input.message_editor.read(cx).text(cx), "say only Q3")
        });
    }

    /// "look in /tmp" reached Claude as "look in /autocompact": Enter took
    /// the menu's first, fuzzy match in the word's place (the sweep of
    /// 2026-11-21).
    #[gpui::test]
    async fn a_slash_word_in_a_message_goes_as_written(cx: &mut TestAppContext) {
        let (input, terminal, _view, mut cx) = open_box(cx).await;
        let idle = prompt("⏵⏵ bypass permissions on (shift+tab to cycle)");
        show(&idle, &terminal, &mut cx);
        input.update(&mut cx, |input, _| {
            input.session_capabilities.write().set_available_commands(vec![
                acp::AvailableCommand::new("autocompact", "Compact on its own"),
                acp::AvailableCommand::new("auto-mode-setup", "Set up auto mode"),
                acp::AvailableCommand::new("terminal-setup", "Set up the terminal"),
            ])
        });
        cx.simulate_input("look in /tmp");
        cx.run_until_parked();
        let menu = input.read_with(&cx, |input, cx| {
            input
                .message_editor
                .read(cx)
                .editor()
                .read(cx)
                .has_visible_completions_menu()
        });
        assert!(menu, "the menu of commands shows for /tmp");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert_eq!(sent(&terminal, &mut cx), ["look in /tmp ", "\r"]);
        input.read_with(&cx, |input, cx| {
            assert_eq!(input.message_editor.read(cx).text(cx), "")
        });
    }

    #[gpui::test]
    async fn a_command_typed_in_full_goes_at_once(cx: &mut TestAppContext) {
        let (input, terminal, _view, mut cx) = open_box(cx).await;
        let idle = prompt("⏵⏵ bypass permissions on (shift+tab to cycle)");
        show(&idle, &terminal, &mut cx);
        input.update(&mut cx, |input, _| {
            input.session_capabilities.write().set_available_commands(vec![
                acp::AvailableCommand::new("add-dir", "Add a new working directory").input(
                    acp::AvailableCommandInput::Unstructured(acp::UnstructuredCommandInput::new(
                        "<path>",
                    )),
                ),
                acp::AvailableCommand::new("clear", "Clear the conversation"),
            ])
        });
        cx.simulate_input("/clear");
        cx.run_until_parked();
        let menu = input.read_with(&cx, |input, cx| {
            input
                .message_editor
                .read(cx)
                .editor()
                .read(cx)
                .has_visible_completions_menu()
        });
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        cx.executor().advance_clock(MENU_KEY_GAP * 2);
        cx.run_until_parked();
        assert_eq!(sent(&terminal, &mut cx).first().map(String::as_str), Some("/clear"), "menu shown: {menu}");
        input.read_with(&cx, |input, cx| {
            assert_eq!(input.message_editor.read(cx).text(cx), "")
        });
    }

    #[gpui::test]
    async fn an_alias_the_menu_doesnt_list_goes_as_typed(cx: &mut TestAppContext) {
        let (input, terminal, _view, mut cx) = open_box(cx).await;
        let idle = prompt("⏵⏵ bypass permissions on (shift+tab to cycle)");
        show(&idle, &terminal, &mut cx);
        input.update(&mut cx, |input, _| {
            input.session_capabilities.write().set_available_commands(vec![
                acp::AvailableCommand::new("add-dir", "Add a new working directory"),
                acp::AvailableCommand::new(
                    "chrome-devtools-mcp:troubleshooting",
                    "Troubleshoot Chrome DevTools",
                ),
                acp::AvailableCommand::new("usage", "Show usage"),
            ])
        });
        cx.simulate_input("/cost");
        cx.run_until_parked();
        let menu = input.read_with(&cx, |input, cx| {
            input
                .message_editor
                .read(cx)
                .editor()
                .read(cx)
                .has_visible_completions_menu()
        });
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        cx.executor().advance_clock(MENU_KEY_GAP * 2);
        cx.run_until_parked();
        assert_eq!(
            sent(&terminal, &mut cx).first().map(String::as_str),
            Some("/cost"),
            "menu shown: {menu}"
        );
    }

    /// After /exit, or /background, the tab shows Claude's list of
    /// sessions, where what you type starts a new session: the keys stay
    /// in the box through every frame on the way, also the empty screen
    /// Claude shows first and a tab of 30 columns. In the full run of
    /// 2026-11-21 the empty screen once stayed long enough to count as
    /// what the command leads to and got the keys, until the list was
    /// known (`narrow_exit_then_message`). The frames are a tab of 30
    /// columns with Claude Code 2.1.330 on a test instance that day.
    #[gpui::test]
    async fn the_frames_after_exit_never_get_the_keys(cx: &mut TestAppContext) {
        let narrow_rule = "────────────────────────────────────────────────────";
        let list = format!(
            "Claude Code v2.1.330\nNew sessions: Haiku 5.5 · medium effort\n/tmp/e2e-sb/s1/r/alpha\n1 working\n  Needs input\n  Sessions that have a question or need your\n  decision land here\n  Working\n  Sessions at work, even after you exit. New ones\n  default to a git worktree\n❯ ✻ current session                               2s\n  Completed\n  Finished sessions wait here for you to review\n  A different way to work with Claude: hand off a\n  bigger task than you would chat through, and\n  Claude organizes it in the sections above so you\n  know when it needs you.\n{narrow_rule}\n❯ describe a task for a new session\n{narrow_rule}\n  enter to return · ? for shortcuts\n"
        );
        // Drawn from the top, before its input row is there.
        let first_rows = "Claude Code v2.1.330\nNew sessions: Haiku 5.5 · medium effort\n/tmp/e2e-sb/s1/r/alpha\n1 working\n";
        // The frames as they came, and over a connection so slow that the
        // list's first rows come more than a second after the Enter.
        for (command, slow) in [("/exit", false), ("/exit", true), ("/background", false)] {
            let (input, terminal, view, mut cx) = open_box(cx).await;
            let idle = prompt("⏵⏵ bypass permissions on (shift+tab to cycle)");
            show(&idle, &terminal, &mut cx);
            cx.executor().advance_clock(TYPING_PAUSE);
            cx.simulate_input(command);
            cx.simulate_keystrokes("enter");
            cx.run_until_parked();
            cx.executor().advance_clock(MENU_KEY_GAP * 2);
            cx.run_until_parked();
            assert_eq!(sent(&terminal, &mut cx), [command, "\x1b", "\r"]);
            let frames = if slow {
                cx.executor().advance_clock(TYPING_PAUSE * 2);
                cx.run_until_parked();
                vec![first_rows, list.as_str()]
            } else {
                vec!["", first_rows, list.as_str()]
            };
            for frame in frames {
                // Each stays longer than a screen needs to count.
                terminal.update(&mut cx, |terminal, cx| {
                    terminal.write_output(b"\x1b[2J\x1b[H", cx);
                    if !frame.is_empty() {
                        terminal.write_output("\n".repeat(60).as_bytes(), cx);
                        terminal.write_output(frame.trim_end().as_bytes(), cx);
                    }
                });
                cx.run_until_parked();
                cx.executor().advance_clock(SCREEN_SETTLE * 2);
                cx.run_until_parked();
                cx.update(|window, cx| {
                    let _ = window.draw(cx);
                    assert!(
                        !view.read(cx).terminal_is_focused(window),
                        "after {command} the keys went to {frame:?}"
                    );
                });
            }
            cx.update(|window, cx| {
                assert_eq!(
                    input.read(cx).note_text(window, cx).as_deref(),
                    Some("Claude lists its sessions")
                );
            });
            assert!(sent(&terminal, &mut cx).is_empty());
        }
    }

    #[gpui::test]
    async fn nothing_goes_into_claudes_list_of_sessions(cx: &mut TestAppContext) {
        let (input, terminal, _view, mut cx) = open_box(cx).await;
        let idle = prompt("⏵⏵ bypass permissions on (shift+tab to cycle)");
        show(&idle, &terminal, &mut cx);
        // After /exit in a background session's tab, Claude lists its
        // sessions; a message there would start a new one.
        let list = format!(
            "Background sessions\n  ● say only OK  idle\n{RULE}\n❯ describe a task for a new session\n{RULE}\n  enter to open · ? for shortcuts\n"
        );
        show(&list, &terminal, &mut cx);
        input.read_with(&cx, |input, _| assert_eq!(input.screen, Screen::Other));
        cx.simulate_input("echo SHOULD_NOT_RUN");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        cx.executor().advance_clock(Duration::from_secs(15));
        cx.run_until_parked();
        assert!(sent(&terminal, &mut cx).is_empty());
        input.read_with(&cx, |input, cx| {
            assert_eq!(input.message_editor.read(cx).text(cx), "echo SHOULD_NOT_RUN")
        });
    }

    #[gpui::test]
    async fn a_message_right_after_a_command_goes_without_a_space(cx: &mut TestAppContext) {
        let (_input, terminal, _view, mut cx) = open_box(cx).await;
        let idle = prompt("⏵⏵ bypass permissions on (shift+tab to cycle)");
        show(&idle, &terminal, &mut cx);
        cx.simulate_input("/clear");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        cx.executor().advance_clock(MENU_KEY_GAP * 2);
        cx.run_until_parked();
        assert_eq!(sent(&terminal, &mut cx), ["/clear", "\x1b", "\r"]);
        // Claude hasn't taken the command from its input row yet; it is no
        // text typed into the terminal.
        show(
            &format!(
                "{RULE}\n❯ /clear\n{RULE}\n  ⏵⏵ bypass permissions on (shift+tab to cycle)\n"
            ),
            &terminal,
            &mut cx,
        );
        cx.simulate_input("say only Y");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        cx.executor().advance_clock(Duration::from_secs(2));
        cx.run_until_parked();
        // The command's Enter goes once more for a command Claude kept, and
        // Claude takes it then.
        show(&idle, &terminal, &mut cx);
        cx.executor().advance_clock(Duration::from_secs(1));
        cx.run_until_parked();
        let sent = sent(&terminal, &mut cx);
        assert!(sent.contains(&"say only Y ".to_string()), "{sent:?}");
    }

    #[gpui::test]
    async fn a_message_after_a_command_claude_never_took_comes_back(cx: &mut TestAppContext) {
        let (input, terminal, _view, mut cx) = open_box(cx).await;
        let idle = prompt("⏵⏵ bypass permissions on (shift+tab to cycle)");
        show(&idle, &terminal, &mut cx);
        cx.simulate_input("/exit");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        cx.simulate_input("say only Z");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        // Over a slow connection only the echo of the command comes back, and
        // nothing after it for longer than the box waits.
        cx.executor().advance_clock(MENU_KEY_GAP * 3);
        cx.run_until_parked();
        show(
            &format!(
                "{RULE}\n❯ /exit\n{RULE}\n  ⏵⏵ bypass permissions on (shift+tab to cycle)\n"
            ),
            &terminal,
            &mut cx,
        );
        for _ in 0..80 {
            cx.executor().advance_clock(Duration::from_millis(100));
            cx.run_until_parked();
        }
        let sent = sent(&terminal, &mut cx);
        assert!(!sent.iter().any(|sent| sent.contains("say only Z")), "{sent:?}");
        input.read_with(&cx, |input, cx| {
            assert_eq!(input.message_editor.read(cx).text(cx), "say only Z");
            assert!(input.sending.is_none());
        });
    }

    #[gpui::test]
    #[allow(
        clippy::disallowed_methods,
        reason = "the box counted a command's age in real time"
    )]
    async fn a_message_long_after_a_command_still_waits_for_its_screen(
        cx: &mut TestAppContext,
    ) {
        let (input, terminal, _view, mut cx) = open_box(cx).await;
        let idle = prompt("⏵⏵ bypass permissions on (shift+tab to cycle)");
        show(&idle, &terminal, &mut cx);
        cx.simulate_input("/exit");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        cx.executor().advance_clock(MENU_KEY_GAP * 3);
        cx.run_until_parked();
        // Nothing comes back for a while, as when the connection stalls,
        // longer than the command counted as on its way.
        std::thread::sleep(Duration::from_millis(2100));
        cx.simulate_input("say only Z");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        for _ in 0..80 {
            cx.executor().advance_clock(Duration::from_millis(100));
            cx.run_until_parked();
        }
        let sent = sent(&terminal, &mut cx);
        assert!(!sent.iter().any(|sent| sent.contains("say only Z")), "{sent:?}");
        input.read_with(&cx, |input, cx| {
            assert_eq!(input.message_editor.read(cx).text(cx), "say only Z");
            assert!(input.sending.is_none());
        });
    }

    #[gpui::test]
    async fn a_message_after_exit_waits_for_what_the_empty_input_row_leads_to(
        cx: &mut TestAppContext,
    ) {
        let (input, terminal, _view, mut cx) = open_box(cx).await;
        let idle = prompt("⏵⏵ bypass permissions on (shift+tab to cycle)");
        show(&idle, &terminal, &mut cx);
        cx.simulate_input("/exit");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        cx.simulate_input("say only Z");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        cx.executor().advance_clock(MENU_KEY_GAP * 3);
        cx.run_until_parked();
        // Claude empties its input row first, and lists its sessions a moment
        // later.
        terminal.update(&mut cx, |terminal, cx| {
            terminal.write_output(b"\x1b[2J\x1b[H", cx);
            terminal.write_output("\n".repeat(60).as_bytes(), cx);
            terminal.write_output(idle.trim_end().as_bytes(), cx);
        });
        cx.run_until_parked();
        cx.executor().advance_clock(Duration::from_millis(120));
        cx.run_until_parked();
        let list = format!(
            "Background sessions\n  ● say only OK  idle\n{RULE}\n❯ describe a task for a new session\n{RULE}\n  enter to open · ? for shortcuts\n"
        );
        show(&list, &terminal, &mut cx);
        for _ in 0..40 {
            cx.executor().advance_clock(Duration::from_millis(100));
            cx.run_until_parked();
        }
        let sent = sent(&terminal, &mut cx);
        assert!(!sent.iter().any(|sent| sent.contains("say only Z")), "{sent:?}");
        input.read_with(&cx, |input, cx| {
            assert_eq!(input.message_editor.read(cx).text(cx), "say only Z");
        });
    }

    #[gpui::test]
    async fn a_message_sent_after_exit_emptied_the_input_row_waits_for_the_list(
        cx: &mut TestAppContext,
    ) {
        let (input, terminal, _view, mut cx) = open_box(cx).await;
        let idle = prompt("⏵⏵ bypass permissions on (shift+tab to cycle)");
        show(&idle, &terminal, &mut cx);
        cx.simulate_input("/exit");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        cx.executor().advance_clock(MENU_KEY_GAP * 3);
        cx.run_until_parked();
        // Claude empties its input row, and only then you send the message;
        // its list of sessions comes 400 ms later over a slow connection.
        terminal.update(&mut cx, |terminal, cx| {
            terminal.write_output(b"\x1b[2J\x1b[H", cx);
            terminal.write_output("\n".repeat(60).as_bytes(), cx);
            terminal.write_output(idle.trim_end().as_bytes(), cx);
        });
        cx.run_until_parked();
        cx.simulate_input("say only Z");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        cx.executor().advance_clock(Duration::from_millis(400));
        cx.run_until_parked();
        let list = format!(
            "Background sessions\n  ● say only OK  idle\n{RULE}\n❯ describe a task for a new session\n{RULE}\n  enter to open · ? for shortcuts\n"
        );
        show(&list, &terminal, &mut cx);
        for _ in 0..80 {
            cx.executor().advance_clock(Duration::from_millis(100));
            cx.run_until_parked();
        }
        let sent = sent(&terminal, &mut cx);
        assert!(!sent.iter().any(|sent| sent.contains("say only Z")), "{sent:?}");
        input.read_with(&cx, |input, cx| {
            assert_eq!(input.message_editor.read(cx).text(cx), "say only Z");
        });
    }

    #[gpui::test]
    async fn a_message_right_after_a_command_was_taken_waits_for_the_screen_to_settle(
        cx: &mut TestAppContext,
    ) {
        let (_input, terminal, _view, mut cx) = open_box(cx).await;
        let idle = prompt("⏵⏵ bypass permissions on (shift+tab to cycle)");
        show(&idle, &terminal, &mut cx);
        cx.simulate_input("/clear");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        cx.executor().advance_clock(MENU_KEY_GAP * 3);
        cx.run_until_parked();
        // Claude took the command: its input row is empty. A panel the
        // command leads to comes 150 ms after the next message was sent.
        terminal.update(&mut cx, |terminal, cx| {
            terminal.write_output(b"\x1b[2J\x1b[H", cx);
            terminal.write_output("\n".repeat(60).as_bytes(), cx);
            terminal.write_output(idle.trim_end().as_bytes(), cx);
        });
        cx.run_until_parked();
        cx.simulate_input("say only Y");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        cx.executor().advance_clock(Duration::from_millis(150));
        cx.run_until_parked();
        terminal.update(&mut cx, |terminal, cx| {
            terminal.write_output(b"\x1b[2J\x1b[H", cx);
            terminal.write_output("\n".repeat(60).as_bytes(), cx);
            terminal.write_output(b"  Status   Config   Usage\n\n  Esc to cancel", cx);
        });
        for _ in 0..40 {
            cx.executor().advance_clock(Duration::from_millis(100));
            cx.run_until_parked();
        }
        let sent = sent(&terminal, &mut cx);
        assert!(!sent.iter().any(|sent| sent.contains("say only Y")), "{sent:?}");
    }

    #[gpui::test]
    async fn text_mentioning_the_command_in_claudes_input_row_doesnt_hold_the_next_message(
        cx: &mut TestAppContext,
    ) {
        let (_input, terminal, _view, mut cx) = open_box(cx).await;
        let idle = prompt("⏵⏵ bypass permissions on (shift+tab to cycle)");
        show(&idle, &terminal, &mut cx);
        cx.simulate_input("/clear");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        cx.executor().advance_clock(MENU_KEY_GAP * 3);
        cx.run_until_parked();
        // You typed text that mentions the command into Claude's own row.
        show(
            &format!(
                "{RULE}\n❯ after /clear the notes\n{RULE}\n  ⏵⏵ bypass permissions on (shift+tab to cycle)\n"
            ),
            &terminal,
            &mut cx,
        );
        cx.simulate_input("say only W");
        cx.simulate_keystrokes("enter");
        for _ in 0..10 {
            cx.executor().advance_clock(Duration::from_millis(100));
            cx.run_until_parked();
        }
        // The box cleared what you typed there, and Claude's row is empty.
        show(&idle, &terminal, &mut cx);
        for _ in 0..30 {
            cx.executor().advance_clock(Duration::from_millis(100));
            cx.run_until_parked();
        }
        let sent = sent(&terminal, &mut cx);
        assert!(sent.iter().any(|sent| sent.contains("say only W")), "{sent:?}");
    }

    #[gpui::test]
    async fn text_in_claudes_input_row_goes_out_of_it_before_the_next_message(
        cx: &mut TestAppContext,
    ) {
        let (input, terminal, _view, mut cx) = open_box(cx).await;
        let idle = prompt("⏵⏵ bypass permissions on (shift+tab to cycle)");
        show(&idle, &terminal, &mut cx);
        cx.simulate_input("/clear");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        cx.executor().advance_clock(MENU_KEY_GAP * 3);
        cx.run_until_parked();
        // Claude took the command, and then you typed into its input row in
        // the terminal.
        show(&idle, &terminal, &mut cx);
        show(
            &format!(
                "● Done.\n{RULE}\n❯ typed here\n{RULE}\n  ⏵⏵ bypass permissions on (shift+tab to cycle)\n"
            ),
            &terminal,
            &mut cx,
        );
        sent(&terminal, &mut cx);
        cx.simulate_input("say only Y");
        cx.simulate_keystrokes("enter");
        for _ in 0..25 {
            cx.executor().advance_clock(Duration::from_millis(100));
            cx.run_until_parked();
        }
        // It goes from Claude's input row first, once it stood there
        // unchanged for 2 s, Ctrl+U for each row, and the message waits
        // for the row to be empty.
        let cleared = sent(&terminal, &mut cx);
        assert!(
            !cleared.is_empty() && cleared.concat().bytes().all(|byte| byte == 0x15),
            "{cleared:?}"
        );
        show(&idle, &terminal, &mut cx);
        for _ in 0..30 {
            cx.executor().advance_clock(Duration::from_millis(100));
            cx.run_until_parked();
        }
        // Alone: until 2026-11-21 it followed the text after a space.
        assert_eq!(sent(&terminal, &mut cx), ["say only Y ", "\r"]);
        // Up in the box brings the text back.
        input.read_with(&cx, |input, _| {
            assert!(input.sent.contains(&"typed here".to_string()), "{:?}", input.sent)
        });
    }

    #[gpui::test]
    async fn a_message_after_exit_waits_while_claude_still_draws(cx: &mut TestAppContext) {
        let (input, terminal, _view, mut cx) = open_box(cx).await;
        let idle = prompt("⏵⏵ bypass permissions on (shift+tab to cycle)");
        show(&idle, &terminal, &mut cx);
        cx.simulate_input("/exit");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        cx.simulate_input("say only Z");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        cx.executor().advance_clock(MENU_KEY_GAP * 3);
        cx.run_until_parked();
        // Claude empties its input row, draws once more, and lists its
        // sessions only after the 300 ms the box waits, over a slow link.
        let draw = |rows: &str, terminal: &Entity<Terminal>, cx: &mut VisualTestContext| {
            terminal.update(cx, |terminal, cx| {
                terminal.write_output(b"\x1b[2J\x1b[H", cx);
                terminal.write_output("\n".repeat(60).as_bytes(), cx);
                terminal.write_output(rows.trim_end().as_bytes(), cx);
            });
            cx.run_until_parked();
        };
        draw(&idle, &terminal, &mut cx);
        cx.executor().advance_clock(Duration::from_millis(200));
        cx.run_until_parked();
        draw(&idle, &terminal, &mut cx);
        cx.executor().advance_clock(Duration::from_millis(250));
        cx.run_until_parked();
        let list = format!(
            "Background sessions\n  ● say only OK  idle\n{RULE}\n❯ describe a task for a new session\n{RULE}\n  enter to open · ? for shortcuts\n"
        );
        show(&list, &terminal, &mut cx);
        for _ in 0..40 {
            cx.executor().advance_clock(Duration::from_millis(100));
            cx.run_until_parked();
        }
        let sent = sent(&terminal, &mut cx);
        assert!(!sent.iter().any(|sent| sent.contains("say only Z")), "{sent:?}");
        input.read_with(&cx, |input, cx| {
            assert_eq!(input.message_editor.read(cx).text(cx), "say only Z");
        });
    }

    #[gpui::test]
    async fn a_draft_waiting_here_that_went_from_another_box_doesnt_go_again(
        cx: &mut TestAppContext,
    ) {
        let (input, terminal, _view, mut cx) = open_box(cx).await;
        input.update(&mut cx, |input, _| {
            input.context.session_id = Rc::new(|_| Some("s1".to_string()));
        });
        // Claude shows a panel, so the message waits for its input row.
        show("  Status   Config   Usage\n\n  Esc to cancel\n", &terminal, &mut cx);
        cx.simulate_input("say only W");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        let taken = input.read_with(&cx, |input, _| {
            assert!(input.pending.is_some() && input.sending.is_some());
            input.taken_text.clone()
        });
        // Another box of the session held the same draft and sent it, and
        // saved its draft then.
        let other_draft = r#"{"blocks":[],"local_files":[],"sent":["say only W"]}"#.to_string();
        let other_box = terminal.entity_id();
        cx.update(|_, cx| {
            cx.default_global::<LatestDrafts>()
                .0
                .insert("s1".to_string(), Some(other_draft.clone()));
            cx.default_global::<SentMessages>().0.insert(
                "s1".to_string(),
                vec![SentMessage {
                    sender: other_box,
                    identity: identity_hash(&taken),
                    text: 0,
                    at: Instant::now(),
                }],
            );
        });
        cx.run_until_parked();
        show(
            &prompt("⏵⏵ bypass permissions on (shift+tab to cycle)"),
            &terminal,
            &mut cx,
        );
        cx.executor().advance_clock(Duration::from_secs(2));
        cx.run_until_parked();
        let sent = sent(&terminal, &mut cx);
        assert!(!sent.iter().any(|sent| sent.contains("say only W")), "{sent:?}");
        input.read_with(&cx, |input, cx| {
            assert!(input.pending.is_none() && input.sending.is_none());
            assert_eq!(input.message_editor.read(cx).text(cx), "");
            // Nothing of it is left to save over the other box's draft.
            assert!(!input.saves_on_close(cx));
        });
        cx.update(|_, cx| {
            assert_eq!(
                cx.default_global::<LatestDrafts>().0.get("s1"),
                Some(&Some(other_draft))
            );
        });
    }

    #[gpui::test]
    async fn escape_right_after_a_command_leaves_no_wait_for_it(cx: &mut TestAppContext) {
        let (input, terminal, _view, mut cx) = open_box(cx).await;
        let idle = prompt("⏵⏵ bypass permissions on (shift+tab to cycle)");
        show(&idle, &terminal, &mut cx);
        cx.simulate_input("/exit");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        // Escape before the keys that close Claude's menu went.
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        cx.executor().advance_clock(Duration::from_secs(1));
        cx.run_until_parked();
        show(&idle, &terminal, &mut cx);
        sent(&terminal, &mut cx);
        cx.simulate_input("say only Z");
        cx.simulate_keystrokes("enter");
        for _ in 0..30 {
            cx.executor().advance_clock(Duration::from_millis(100));
            cx.run_until_parked();
        }
        let sent = sent(&terminal, &mut cx);
        assert!(sent.iter().any(|sent| sent.contains("say only Z")), "{sent:?}");
        input.read_with(&cx, |input, _| assert_eq!(input.menu_keys_left.get(), 0));
    }

    #[gpui::test]
    async fn a_message_after_a_command_reads_what_the_terminal_shows_now(
        cx: &mut TestAppContext,
    ) {
        let (input, terminal, _view, mut cx) = open_box(cx).await;
        let idle = prompt("⏵⏵ bypass permissions on (shift+tab to cycle)");
        show(&idle, &terminal, &mut cx);
        cx.simulate_input("/exit");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        cx.simulate_input("say only Z");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        cx.executor().advance_clock(MENU_KEY_GAP * 3);
        cx.run_until_parked();
        // Over a slow link the first frame after the Enter is the command's
        // echo under Claude's menu, which reads as another screen, and then
        // Claude's input row still holding the command.
        show(
            "  /exit                Exit the REPL\n  /export              Export the conversation\n",
            &terminal,
            &mut cx,
        );
        show(
            &format!(
                "{RULE}\n❯ /exit\n{RULE}\n  ⏵⏵ bypass permissions on (shift+tab to cycle)\n"
            ),
            &terminal,
            &mut cx,
        );
        for _ in 0..60 {
            cx.executor().advance_clock(Duration::from_millis(100));
            cx.run_until_parked();
        }
        let sent = sent(&terminal, &mut cx);
        assert!(!sent.iter().any(|sent| sent.contains("say only Z")), "{sent:?}");
        input.read_with(&cx, |input, cx| {
            assert_eq!(input.message_editor.read(cx).text(cx), "say only Z");
        });
    }

    #[gpui::test]
    async fn a_draft_another_box_saved_over_is_saved_again_on_close(cx: &mut TestAppContext) {
        let (input, _terminal, _view, mut cx) = open_box(cx).await;
        input.update(&mut cx, |input, _| {
            input.context.session_id = Rc::new(|_| Some("s7".to_string()));
        });
        cx.simulate_input("draft Y");
        cx.run_until_parked();
        cx.update(|_, cx| {
            input.update(cx, |input, cx| input.save_draft_now(cx)).detach();
        });
        cx.run_until_parked();
        // What it saved is the saved draft: nothing to save on close.
        input.read_with(&cx, |input, cx| assert!(!input.saves_on_close(cx)));
        // Another window's box of the session saved over it.
        cx.update(|_, cx| {
            cx.default_global::<LatestDrafts>()
                .0
                .insert("s7".to_string(), Some(r#"{"blocks":[],"local_files":[],"sent":["x"]}"#.to_string()));
        });
        input.read_with(&cx, |input, cx| assert!(input.saves_on_close(cx)));
        // A box that only shows what it got back saves nothing.
        input.update(&mut cx, |input, cx| {
            input.restored_text = Some(input.message_editor.read(cx).text(cx));
        });
        input.read_with(&cx, |input, cx| assert!(!input.saves_on_close(cx)));
    }

    #[gpui::test]
    async fn a_message_waiting_for_the_preview_comes_back_after_the_first(
        cx: &mut TestAppContext,
    ) {
        let (input, terminal, _view, mut cx) = open_tab(true, cx).await;
        let preview =
            format!("● Done.\n{RULE}\n❯ \n{RULE}\n  Claude starts when you send a message\n");
        show(&preview, &terminal, &mut cx);
        cx.simulate_input("first A");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert_eq!(sent(&terminal, &mut cx), ["first A", "\r"]);
        terminal.update(&mut cx, |terminal, cx| {
            terminal.write_output(b"\x1b]0;claude\x07", cx)
        });
        cx.executor().advance_clock(Duration::from_secs(1));
        cx.run_until_parked();
        cx.simulate_input("second B");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        terminal.update(&mut cx, |terminal, cx| {
            terminal.write_output(
                format!("\x1b]0;{PREVIEW_NOT_STARTED_TITLE}\x07").as_bytes(),
                cx,
            )
        });
        show(&preview, &terminal, &mut cx);
        for _ in 0..20 {
            cx.executor().advance_clock(Duration::from_millis(100));
            cx.run_until_parked();
        }
        let sent = sent(&terminal, &mut cx);
        assert!(!sent.iter().any(|sent| sent.contains("second B")), "{sent:?}");
        input.read_with(&cx, |input, cx| {
            assert_eq!(input.message_editor.read(cx).text(cx), "first A\nsecond B");
            assert!(input.sending.is_none());
        });
    }

    #[gpui::test]
    async fn a_command_typed_while_a_message_waits_goes_after_it(cx: &mut TestAppContext) {
        let (input, terminal, _view, mut cx) = open_box(cx).await;
        input.update(&mut cx, |input, _| {
            input.session_capabilities.write().set_available_commands(vec![
                acp::AvailableCommand::new("add-dir", "Add a new working directory"),
                acp::AvailableCommand::new("clear", "Clear the conversation"),
            ])
        });
        // Claude shows a panel, so the message waits for its input row.
        show(
            "  Status   Config   Usage\n\n  Esc to cancel\n",
            &terminal,
            &mut cx,
        );
        cx.simulate_input("say only W");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert!(input.read_with(&cx, |input, _| input.sending.is_some()));
        cx.simulate_input("/clear");
        cx.run_until_parked();
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        // The command waits behind the message, out of the box; the Enter
        // didn't pick /add-dir from the menu.
        input.read_with(&cx, |input, cx| {
            assert!(input.message_editor.read(cx).is_empty(cx));
            assert_eq!(queued_texts(input), ["/clear"]);
        });
        show_idle(&terminal, &mut cx);
        let sent = sent(&terminal, &mut cx);
        assert_eq!(sent.first().map(String::as_str), Some("say only W "), "{sent:?}");
        assert!(sent.iter().any(|text| text == "/clear"), "{sent:?}");
        assert!(!sent.iter().any(|text| text.contains("/add-dir")), "{sent:?}");
        input.read_with(&cx, |input, _| {
            assert!(input.queued.is_empty() && input.sending.is_none())
        });
    }

    fn queued_texts(input: &ClaudeInput) -> Vec<String> {
        input.queued.iter().map(|message| message.plain.clone()).collect()
    }

    /// The order in which `texts` went to the terminal.
    fn went_in_order(sent: &[String], texts: &[&str]) -> bool {
        let places: Vec<Option<usize>> = texts
            .iter()
            .map(|text| sent.iter().position(|sent| sent.trim_end() == *text))
            .collect();
        places.iter().all(Option::is_some) && places.windows(2).all(|pair| pair[0] < pair[1])
    }

    /// Waits for Claude's input row with three messages: one on its way and
    /// two behind it.
    async fn three_waiting(
        cx: &mut TestAppContext,
    ) -> (Entity<ClaudeInput>, Entity<Terminal>, VisualTestContext) {
        let (input, terminal, _view, mut cx) = open_box(cx).await;
        show(
            "  Status   Config   Usage\n\n  Esc to cancel\n",
            &terminal,
            &mut cx,
        );
        for text in ["say only A", "say only B", "say only C"] {
            cx.simulate_input(text);
            cx.simulate_keystrokes("enter");
            cx.run_until_parked();
        }
        input.read_with(&cx, |input, cx| {
            assert!(input.sending.is_some());
            assert_eq!(queued_texts(input), ["say only B", "say only C"]);
            assert!(input.message_editor.read(cx).is_empty(cx));
        });
        assert!(sent(&terminal, &mut cx).is_empty());
        (input, terminal, cx)
    }

    fn show_idle(terminal: &Entity<Terminal>, cx: &mut VisualTestContext) {
        show(&prompt("⏵⏵ bypass permissions on (shift+tab to cycle)"), terminal, cx);
        pass_time(terminal, cx);
    }

    /// Lets sixteen seconds pass, a tenth at a time, as each wait checks
    /// again, and draws what Claude draws for a message pasted meanwhile:
    /// the message in the conversation above an empty input row. The next
    /// message goes only once a screen has shown the one before
    /// (`pasted_unshown`).
    fn pass_time(terminal: &Entity<Terminal>, cx: &mut VisualTestContext) {
        for _ in 0..160 {
            cx.executor().advance_clock(Duration::from_millis(100));
            cx.run_until_parked();
            let written = terminal.update(cx, |terminal, _| terminal.take_input_log());
            for bytes in written {
                let text = String::from_utf8_lossy(&bytes).into_owned();
                if text.len() > 1 && text.ends_with(' ') && !text.starts_with('/') {
                    draw(&took(text.trim_end()), terminal, cx);
                }
                PLAYED.with_borrow_mut(|played| played.push(text));
            }
        }
    }

    #[gpui::test]
    async fn messages_sent_while_one_waits_go_one_after_another(cx: &mut TestAppContext) {
        let (input, terminal, mut cx) = three_waiting(cx).await;
        show_idle(&terminal, &mut cx);
        let sent = sent(&terminal, &mut cx);
        assert!(went_in_order(&sent, &["say only A", "say only B", "say only C"]), "{sent:?}");
        input.read_with(&cx, |input, _| {
            assert!(input.queued.is_empty() && input.sending.is_none())
        });
    }

    /// While a message waits and its note stays the same, the box isn't
    /// drawn again. Before 2026-11-18 the wait set the same note and drew
    /// the window ten times a second, also behind a question nobody answers.
    #[gpui::test]
    async fn a_waiting_message_draws_the_box_again_only_when_its_note_changes(
        cx: &mut TestAppContext,
    ) {
        let (input, terminal, mut cx) = three_waiting(cx).await;
        pass_time(&terminal, &mut cx);
        let notified = Rc::new(Cell::new(0));
        let _subscription = cx.update(|_, cx| {
            let notified = notified.clone();
            cx.observe(&input, move |_, _| notified.set(notified.get() + 1))
        });
        pass_time(&terminal, &mut cx);
        input.read_with(&cx, |input, _| {
            assert!(input.sending.is_some());
            assert_eq!(
                input.send_note.as_ref().map(|note| note.text.as_ref()),
                Some("Sends after Claude's question")
            );
        });
        assert!(notified.get() <= 3, "drawn again {} times in 6 s", notified.get());
    }

    /// A message sent while the waiting ones go, between two of them, goes
    /// after them all. Before 2026-11-18 it went at once in the moment the
    /// box waits for Claude to take the message it just pasted, ahead of
    /// the ones that waited before it.
    #[gpui::test]
    async fn a_message_sent_between_two_waiting_ones_goes_after_them(cx: &mut TestAppContext) {
        let (input, terminal, mut cx) = three_waiting(cx).await;
        terminal.update(&mut cx, |terminal, cx| {
            terminal.write_output(b"\x1b[2J\x1b[H", cx);
            terminal.write_output("\n".repeat(60).as_bytes(), cx);
            terminal.write_output(
                prompt("⏵⏵ bypass permissions on (shift+tab to cycle)")
                    .trim_end()
                    .as_bytes(),
                cx,
            );
        });
        // Until the first one went: the second one waits for Claude to take
        // it.
        let mut went = Vec::new();
        for _ in 0..30 {
            cx.executor().advance_clock(Duration::from_millis(100));
            cx.run_until_parked();
            went.extend(sent(&terminal, &mut cx));
            if went.iter().any(|text| text == "say only A ") {
                break;
            }
        }
        assert!(went.iter().any(|text| text == "say only A "), "{went:?}");
        assert!(!went.iter().any(|text| text == "say only B "), "{went:?}");
        cx.simulate_input("say only D");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        // Claude shows the first one, and so the others as they come.
        draw(&took("say only A"), &terminal, &mut cx);
        pass_time(&terminal, &mut cx);
        went.extend(sent(&terminal, &mut cx));
        assert!(
            went_in_order(&went, &["say only A", "say only B", "say only C", "say only D"]),
            "{went:?}"
        );
        input.read_with(&cx, |input, _| {
            assert!(input.queued.is_empty() && input.sending.is_none())
        });
    }

    /// The Enter of an empty box reaches Claude also between two waiting
    /// messages, while the box waits for Claude to take the one it just
    /// pasted (from 2026-11-18 to 2026-11-19 it was dropped there).
    #[gpui::test]
    async fn enter_in_the_empty_box_reaches_claude_between_two_waiting_messages(
        cx: &mut TestAppContext,
    ) {
        let (input, terminal, mut cx) = three_waiting(cx).await;
        // Claude keeps the message in its input row, as one that ends with
        // an image's path.
        let kept = format!(
            "● Done.\n{RULE}\n❯ say only A\n{RULE}\n  ⏵⏵ bypass permissions on (shift+tab to cycle)\n"
        );
        terminal.update(&mut cx, |terminal, cx| {
            terminal.write_output(b"\x1b[2J\x1b[H", cx);
            terminal.write_output("\n".repeat(60).as_bytes(), cx);
            terminal.write_output(
                prompt("⏵⏵ bypass permissions on (shift+tab to cycle)")
                    .trim_end()
                    .as_bytes(),
                cx,
            );
        });
        let mut went = Vec::new();
        for _ in 0..30 {
            cx.executor().advance_clock(Duration::from_millis(100));
            cx.run_until_parked();
            went.extend(sent(&terminal, &mut cx));
            if went.iter().any(|text| text == "say only A ") {
                break;
            }
        }
        assert!(went.iter().any(|text| text == "say only A "), "{went:?}");
        terminal.update(&mut cx, |terminal, cx| {
            terminal.write_output(b"\x1b[2J\x1b[H", cx);
            terminal.write_output("\n".repeat(60).as_bytes(), cx);
            terminal.write_output(kept.trim_end().as_bytes(), cx);
        });
        cx.run_until_parked();
        input.read_with(&cx, |input, cx| {
            assert!(input.queue_waiter.is_some() && input.sending.is_none());
            assert!(input.message_editor.read(cx).is_empty(cx));
        });
        sent(&terminal, &mut cx);
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert_eq!(sent(&terminal, &mut cx), ["\r"]);
        input.read_with(&cx, |input, _| {
            assert_eq!(queued_texts(input), ["say only B", "say only C"]);
        });
    }

    #[gpui::test]
    async fn a_waiting_message_edited_in_the_box_keeps_its_place(cx: &mut TestAppContext) {
        let (input, terminal, mut cx) = three_waiting(cx).await;
        input.update_in(&mut cx, |input, window, cx| input.edit_waiting(Some(0), window, cx));
        input.read_with(&cx, |input, cx| {
            assert_eq!(input.message_editor.read(cx).text(cx), "say only B");
            assert_eq!(queued_texts(input), ["say only C"]);
        });
        // It comes back selected: what you type takes its place.
        cx.simulate_input("say only X");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        input.read_with(&cx, |input, _| {
            assert_eq!(queued_texts(input), ["say only X", "say only C"])
        });
        show_idle(&terminal, &mut cx);
        let sent = sent(&terminal, &mut cx);
        assert!(went_in_order(&sent, &["say only A", "say only X", "say only C"]), "{sent:?}");
        assert!(!sent.iter().any(|text| text == "say only B "), "{sent:?}");
    }

    #[gpui::test]
    async fn escape_takes_back_every_waiting_message_in_order(cx: &mut TestAppContext) {
        let (input, terminal, mut cx) = three_waiting(cx).await;
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        input.read_with(&cx, |input, cx| {
            assert_eq!(
                input.message_editor.read(cx).text(cx),
                "say only A\n\nsay only B\n\nsay only C"
            );
            assert!(input.queued.is_empty() && input.sending.is_none());
        });
        show_idle(&terminal, &mut cx);
        assert!(sent(&terminal, &mut cx).is_empty());
    }

    /// A command that waits never comes back joined with another message:
    /// Escape brings the one next to go into the box alone, the others
    /// wait behind it, and Enter puts it back in its place, so Claude gets
    /// both, whole and in order. Until 2026-11-21 both came back as one
    /// text, "/compact", an empty line, "say only after", and Enter sent
    /// the command with the message as its input (the second review of
    /// that day, with /context).
    #[gpui::test]
    async fn escape_takes_back_a_waiting_command_alone(cx: &mut TestAppContext) {
        let (input, terminal, _view, mut cx) = open_box(cx).await;
        let working = format!(
            "✻ Flowing… (12s)\n{}",
            prompt("⏵⏵ bypass permissions on · esc to interrupt")
        );
        show(&working, &terminal, &mut cx);
        for text in ["/compact", "say only after"] {
            cx.simulate_input(text);
            cx.simulate_keystrokes("enter");
            cx.run_until_parked();
        }
        cx.executor().advance_clock(Duration::from_millis(300));
        cx.run_until_parked();
        input.read_with(&cx, |input, _| {
            assert!(input.sending.is_some());
            assert_eq!(queued_texts(input), ["say only after"]);
        });
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        input.read_with(&cx, |input, cx| {
            assert_eq!(input.message_editor.read(cx).text(cx), "/compact");
            assert_eq!(queued_texts(input), ["say only after"], "the message waits behind it");
            assert!(input.sending.is_none());
        });
        // Enter puts the command back in its place.
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        cx.executor().advance_clock(Duration::from_millis(300));
        cx.run_until_parked();
        input.read_with(&cx, |input, cx| {
            assert!(input.message_editor.read(cx).is_empty(cx));
            assert!(input.sending.is_some());
            assert_eq!(queued_texts(input), ["say only after"]);
        });
        assert!(sent(&terminal, &mut cx).is_empty());
        let idle = prompt("⏵⏵ bypass permissions on (shift+tab to cycle)");
        for _ in 0..40 {
            show(&idle, &terminal, &mut cx);
            cx.executor().advance_clock(Duration::from_millis(100));
            cx.run_until_parked();
        }
        let sent = sent(&terminal, &mut cx);
        assert!(
            went_in_order(&sent, &["/compact", "say only after"]),
            "each whole, in the order sent: {sent:?}"
        );
        assert!(!sent.iter().any(|sent| sent.contains("/compact\n")), "{sent:?}");
    }

    #[gpui::test]
    async fn the_messages_behind_one_you_edit_wait_for_it(cx: &mut TestAppContext) {
        let (input, terminal, mut cx) = three_waiting(cx).await;
        // The one on its way comes back into the box.
        input.update_in(&mut cx, |input, window, cx| input.edit_waiting(None, window, cx));
        input.read_with(&cx, |input, cx| {
            assert_eq!(input.message_editor.read(cx).text(cx), "say only A");
            assert!(input.sending.is_none());
        });
        show_idle(&terminal, &mut cx);
        assert!(sent(&terminal, &mut cx).is_empty(), "B and C wait for A");
        cx.simulate_input("say only Y");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        pass_time(&terminal, &mut cx);
        let sent = sent(&terminal, &mut cx);
        assert!(went_in_order(&sent, &["say only Y", "say only B", "say only C"]), "{sent:?}");
    }

    #[gpui::test]
    async fn escape_while_you_edit_a_waiting_message_keeps_it_in_the_box(
        cx: &mut TestAppContext,
    ) {
        let (input, terminal, mut cx) = three_waiting(cx).await;
        input.update_in(&mut cx, |input, window, cx| input.edit_waiting(Some(1), window, cx));
        // The editor drops its selection with the first Escape.
        cx.simulate_keystrokes("escape");
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        input.read_with(&cx, |input, cx| {
            assert_eq!(input.editing_queued, None);
            assert_eq!(input.message_editor.read(cx).text(cx), "say only C");
        });
        show_idle(&terminal, &mut cx);
        let sent = sent(&terminal, &mut cx);
        assert!(went_in_order(&sent, &["say only A", "say only B"]), "{sent:?}");
        assert!(!sent.iter().any(|text| text == "say only C "), "{sent:?}");
        input.read_with(&cx, |input, cx| {
            assert_eq!(input.message_editor.read(cx).text(cx), "say only C")
        });
    }

    #[gpui::test]
    async fn a_message_right_after_exit_stays_out_of_the_list_of_sessions(
        cx: &mut TestAppContext,
    ) {
        let (input, terminal, _view, mut cx) = open_box(cx).await;
        let idle = prompt("⏵⏵ bypass permissions on (shift+tab to cycle)");
        show(&idle, &terminal, &mut cx);
        cx.simulate_input("/exit");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        cx.simulate_input("say only Z");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        // Claude lists its sessions while the message waits for the
        // command's keys.
        let list = format!(
            "Background sessions\n  ● say only OK  idle\n{RULE}\n❯ describe a task for a new session\n{RULE}\n  enter to open · ? for shortcuts\n"
        );
        show(&list, &terminal, &mut cx);
        cx.executor().advance_clock(Duration::from_secs(5));
        cx.run_until_parked();
        let sent = sent(&terminal, &mut cx);
        assert!(sent.iter().any(|sent| sent == "/exit"), "{sent:?}");
        assert!(!sent.iter().any(|sent| sent.contains("say only Z")), "{sent:?}");
        input.read_with(&cx, |input, cx| {
            assert_eq!(input.message_editor.read(cx).text(cx), "say only Z")
        });
    }

    #[gpui::test]
    async fn a_message_after_exit_waits_for_claude_to_draw_over_a_slow_connection(
        cx: &mut TestAppContext,
    ) {
        let (input, terminal, _view, mut cx) = open_box(cx).await;
        let idle = prompt("⏵⏵ bypass permissions on (shift+tab to cycle)");
        show(&idle, &terminal, &mut cx);
        cx.simulate_input("/exit");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        cx.simulate_input("say only Z");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        // Nothing comes back from the host for a while: the screen is still
        // the one from before the command, with an empty input row.
        for _ in 0..15 {
            cx.executor().advance_clock(Duration::from_millis(100));
            cx.run_until_parked();
        }
        let early = sent(&terminal, &mut cx);
        assert!(!early.iter().any(|sent| sent.contains("say only Z")), "{early:?}");
        let list = format!(
            "Background sessions\n  ● say only OK  idle\n{RULE}\n❯ describe a task for a new session\n{RULE}\n  enter to return · ? for shortcuts\n"
        );
        show(&list, &terminal, &mut cx);
        cx.executor().advance_clock(Duration::from_secs(5));
        cx.run_until_parked();
        let sent = sent(&terminal, &mut cx);
        assert!(!sent.iter().any(|sent| sent.contains("say only Z")), "{sent:?}");
        input.read_with(&cx, |input, cx| {
            assert_eq!(input.message_editor.read(cx).text(cx), "say only Z")
        });
    }

    #[gpui::test]
    async fn a_command_waits_again_when_claude_starts_working_meanwhile(
        cx: &mut TestAppContext,
    ) {
        let (input, terminal, _view, mut cx) = open_box(cx).await;
        let idle = prompt("⏵⏵ bypass permissions on (shift+tab to cycle)");
        show(&idle, &terminal, &mut cx);
        cx.simulate_input("/compact");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        cx.simulate_input("/copy");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        // The keys of /compact went; /copy waits for Claude to draw after
        // them, and Claude starts compacting: a command queued now would run
        // the menu's first match.
        cx.executor().advance_clock(Duration::from_secs(1));
        cx.run_until_parked();
        show(
            &format!(
                "✻ Compacting conversation… (1s)\n{}",
                prompt("⏵⏵ bypass permissions on · esc to interrupt")
            ),
            &terminal,
            &mut cx,
        );
        cx.executor().advance_clock(Duration::from_secs(3));
        cx.run_until_parked();
        let sent_while_working = sent(&terminal, &mut cx);
        assert!(sent_while_working.iter().any(|sent| sent == "/compact"), "{sent_while_working:?}");
        assert!(!sent_while_working.iter().any(|sent| sent == "/copy"), "{sent_while_working:?}");
        input.read_with(&cx, |input, _| assert!(input.sending.is_some()));
        show(&idle, &terminal, &mut cx);
        cx.executor().advance_clock(Duration::from_secs(3));
        cx.run_until_parked();
        let sent = sent(&terminal, &mut cx);
        assert!(sent.iter().any(|sent| sent == "/copy"), "{sent:?}");
    }

    /// Another Zed tab took the session: a send takes it back with Enter
    /// first, and goes once Claude drew its input row here again.
    #[gpui::test]
    async fn a_send_from_a_watching_tab_takes_the_session_back(cx: &mut TestAppContext) {
        let (input, terminal, _view, mut cx) = open_box(cx).await;
        show(
            &prompt("⏵⏵ bypass permissions on (shift+tab to cycle)"),
            &terminal,
            &mut cx,
        );
        terminal.update(&mut cx, |terminal, cx| {
            terminal.write_output(
                format!("\x1b]0;{}\x07", crate::remote::WATCHING_TITLE).as_bytes(),
                cx,
            )
        });
        show(
            "Shown in another tab or on another Mac. Press Enter to show it here.",
            &terminal,
            &mut cx,
        );
        cx.simulate_input("hello again");
        cx.simulate_keystrokes("enter");
        cx.executor().advance_clock(Duration::from_secs(1));
        cx.run_until_parked();
        assert_eq!(sent(&terminal, &mut cx), ["\r"]);
        input.read_with(&cx, |input, _| assert!(input.sending.is_some()));
        // Claude draws the session in this tab again, after longer than a
        // tab that showed it all along would wait, under the title the
        // script or zed-term's snapshot gives the tab.
        cx.executor().advance_clock(Duration::from_secs(12));
        cx.run_until_parked();
        terminal.update(&mut cx, |terminal, cx| {
            terminal.write_output(b"\x1b]0;claude\x07", cx)
        });
        show(
            &prompt("⏵⏵ bypass permissions on (shift+tab to cycle)"),
            &terminal,
            &mut cx,
        );
        cx.executor().advance_clock(Duration::from_secs(2));
        cx.run_until_parked();
        let sent = sent(&terminal, &mut cx);
        assert!(sent.iter().any(|sent| sent == "hello again "), "{sent:?}");
    }

    /// Every Enter with which the box takes a watched session back is the
    /// one the sidebar's check knows of, so that no second one follows it:
    /// also the Enter before the Escape that stops Claude, and the Enter of
    /// an empty box (before 2026-11-18 only the one before a message).
    #[gpui::test]
    async fn the_sidebar_knows_of_every_enter_the_box_takes_a_session_back_with(
        cx: &mut TestAppContext,
    ) {
        let (input, terminal, _view, mut cx) = open_box(cx).await;
        show(
            &prompt("⏵⏵ bypass permissions on (shift+tab to cycle)"),
            &terminal,
            &mut cx,
        );
        terminal.update(&mut cx, |terminal, cx| {
            terminal.write_output(
                format!("\x1b]0;{}\x07", crate::remote::WATCHING_TITLE).as_bytes(),
                cx,
            )
        });
        show(
            "Another Zed tab opened this session. Press Enter to show it here.",
            &terminal,
            &mut cx,
        );
        sent(&terminal, &mut cx);
        input.update(&mut cx, |input, cx| input.stop_claude(cx));
        assert_eq!(sent(&terminal, &mut cx), ["\r", "\x1b"]);
        // The sidebar's check, for a tab that still watches after your key.
        cx.executor().advance_clock(crate::TAKE_BACK_WAITS);
        assert!(!cx.update(|_, cx| crate::agent_driver::send_take_back(&terminal, cx)));
        assert!(sent(&terminal, &mut cx).is_empty());
        cx.executor().advance_clock(crate::TAKE_BACK_SETTLES);
        input.update_in(&mut cx, |input, window, cx| input.send(false, window, cx));
        assert_eq!(sent(&terminal, &mut cx), ["\r"]);
        cx.executor().advance_clock(crate::TAKE_BACK_WAITS);
        assert!(!cx.update(|_, cx| crate::agent_driver::send_take_back(&terminal, cx)));
        assert!(sent(&terminal, &mut cx).is_empty());
    }

    /// An Enter typed into the terminal of a tab that watches is one the
    /// sidebar's check knows of too (before 2026-11-19 a second one
    /// followed it 0.3 s later when the tab still watched).
    #[gpui::test]
    async fn the_sidebar_knows_of_an_enter_typed_into_a_terminal_that_watches(
        cx: &mut TestAppContext,
    ) {
        let (_input, terminal, view, mut cx) = open_box(cx).await;
        show(
            &prompt("⏵⏵ bypass permissions on (shift+tab to cycle)"),
            &terminal,
            &mut cx,
        );
        terminal.update(&mut cx, |terminal, cx| {
            terminal.write_output(
                format!("\x1b]0;{}\x07", crate::remote::WATCHING_TITLE).as_bytes(),
                cx,
            )
        });
        show(
            "Another Zed tab opened this session. Press Enter to show it here.",
            &terminal,
            &mut cx,
        );
        cx.update(|window, cx| view.read(cx).terminal_focus_handle().focus(window, cx));
        cx.run_until_parked();
        sent(&terminal, &mut cx);
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert_eq!(sent(&terminal, &mut cx), ["\r"]);
        cx.executor().advance_clock(crate::TAKE_BACK_WAITS);
        assert!(!cx.update(|_, cx| crate::agent_driver::send_take_back(&terminal, cx)));
        assert!(sent(&terminal, &mut cx).is_empty());
        // A later one, for a tab that watches again, goes.
        cx.executor().advance_clock(crate::TAKE_BACK_SETTLES);
        assert!(cx.update(|_, cx| crate::agent_driver::send_take_back(&terminal, cx)));
    }

    #[gpui::test]
    async fn a_tab_that_watches_a_live_view_keeps_its_note_in_view(cx: &mut TestAppContext) {
        let (input, terminal, view, mut cx) = open_box(cx).await;
        show(
            &prompt("⏵⏵ bypass permissions on (shift+tab to cycle)"),
            &terminal,
            &mut cx,
        );
        cx.executor().advance_clock(SIZE_CLAIM_DELAY);
        cx.run_until_parked();
        terminal.update(&mut cx, |terminal, cx| {
            terminal.write_output(b"\x1b]0;claude (watching)\x07", cx)
        });
        // zed-term's live view: Claude's screen, with the note in place of
        // its last row.
        show(
            &format!(
                "● Done.\n{RULE}\n❯ \n{RULE}\nShown in another tab or on another Mac. Press Enter to show it here."
            ),
            &terminal,
            &mut cx,
        );
        cx.update(|window, cx| {
            assert_eq!(view.read(cx).bottom_clip().hidden_rows, 0);
            let note = input.read(cx).note(window, cx).map(|note| note.text);
            assert_eq!(note.as_deref(), Some("Shown in another tab or Mac"));
        });
    }

    /// `zed claude send` leaves what you wrote in the box where it is
    /// (before 2026-11-19 its text took the draft's place), and its message
    /// goes behind the ones that wait.
    #[gpui::test]
    async fn a_message_sent_by_command_leaves_the_draft_in_the_box(cx: &mut TestAppContext) {
        let (input, terminal, _view, mut cx) = open_box(cx).await;
        show(
            &prompt("⏵⏵ bypass permissions on (shift+tab to cycle)"),
            &terminal,
            &mut cx,
        );
        cx.simulate_input("my unsent draft, typed by hand");
        input
            .update_in(&mut cx, |input, window, cx| {
                input.send_text("say only DS1", window, cx)
            })
            .unwrap();
        cx.run_until_parked();
        assert_eq!(sent(&terminal, &mut cx), ["say only DS1 ", "\r"]);
        input.read_with(&cx, |input, cx| {
            assert_eq!(input.text(cx), "my unsent draft, typed by hand");
            assert_eq!(input.sent.last().map(String::as_str), Some("say only DS1"));
        });
    }

    #[gpui::test]
    async fn a_message_sent_by_command_goes_behind_the_ones_that_wait(cx: &mut TestAppContext) {
        let (input, terminal, mut cx) = three_waiting(cx).await;
        cx.simulate_input("a draft");
        input
            .update_in(&mut cx, |input, window, cx| {
                input.send_text("say only D", window, cx)
            })
            .unwrap();
        input.read_with(&cx, |input, cx| {
            assert_eq!(queued_texts(input), ["say only B", "say only C", "say only D"]);
            assert_eq!(input.sending_and_working(cx).0, true);
        });
        show_idle(&terminal, &mut cx);
        let sent = sent(&terminal, &mut cx);
        assert!(
            went_in_order(&sent, &["say only A", "say only B", "say only C", "say only D"]),
            "{sent:?}"
        );
        input.read_with(&cx, |input, cx| assert_eq!(input.text(cx), "a draft"));
    }

    #[gpui::test]
    async fn a_side_question_goes_while_claude_works(cx: &mut TestAppContext) {
        let (input, terminal, _view, mut cx) = open_box(cx).await;
        show(
            &format!(
                "✻ Flowing… (12s)\n{}",
                prompt("⏵⏵ bypass permissions on · esc to interrupt")
            ),
            &terminal,
            &mut cx,
        );
        cx.simulate_input("/btw what does this function return?");
        cx.simulate_keystrokes("enter");
        cx.executor().advance_clock(Duration::from_secs(1));
        cx.run_until_parked();
        let sent = sent(&terminal, &mut cx);
        assert!(
            sent.iter().any(|sent| sent == "/btw what does this function return?"),
            "{sent:?}"
        );
        input.read_with(&cx, |input, cx| {
            assert!(input.message_editor.read(cx).is_empty(cx));
        });
        assert!(is_side_question("/btw why?"));
        assert!(!is_side_question("/btw "));
        assert!(!is_side_question("/btwx why?"));
    }

    /// A tab that attaches to a running session says nothing of what
    /// Claude shows while its terminal is still empty (before 2026-11-19:
    /// "Claude shows something above", until `claude attach` drew).
    #[gpui::test]
    async fn an_empty_terminal_shows_nothing_to_use(cx: &mut TestAppContext) {
        let (input, terminal, _view, mut cx) = open_box(cx).await;
        input.update(&mut cx, |input, _| input.prompt_seen = true);
        cx.update(|window, cx| {
            assert_eq!(input.read(cx).note_text(window, cx), None);
        });
        // Claude's transcript view, which is something to use; with text
        // in the box the keys stay there.
        cx.simulate_input("half a thought");
        show(
            &format!("● Done.\n{RULE}\n  Showing detailed transcript · ctrl+o to toggle\n"),
            &terminal,
            &mut cx,
        );
        cx.update(|window, cx| {
            assert_eq!(
                input.read(cx).note_text(window, cx).as_deref(),
                Some("Claude shows something above")
            );
        });
    }

    /// A tab whose script starts a session that didn't run says that
    /// Claude starts, from the title the script sets then until Claude's
    /// input row shows, also over what `claude attach` of Claude Code
    /// 2.1.322 shows meanwhile. Before 2026-11-19 the box said nothing,
    /// with the terminal empty for up to 10 s. A script that attaches to
    /// a session that runs sets no such title, and the box says nothing:
    /// for some hours on 2026-11-19 the sidebar's list at the click
    /// decided, which a host not read yet doesn't have.
    #[gpui::test]
    async fn a_tab_that_starts_claude_says_so_until_its_input_row_shows(cx: &mut TestAppContext) {
        let (input, terminal, _view, mut cx) = open_box(cx).await;
        let note = |cx: &mut VisualTestContext| {
            cx.update(|window, cx| input.read(cx).note_text(window, cx))
        };
        let title = |title: &str, cx: &mut VisualTestContext| {
            terminal.update(cx, |terminal, cx| {
                terminal.write_output(format!("\x1b]0;{title}\x07").as_bytes(), cx)
            });
            cx.executor().advance_clock(Duration::from_millis(200));
            cx.run_until_parked();
        };
        // The script runs, and looks whether the session does.
        title("claude", &mut cx);
        assert_eq!(note(&mut cx), None);
        title(crate::remote::STARTING_TITLE, &mut cx);
        assert_eq!(note(&mut cx).as_deref(), Some("Starting Claude…"));
        // `claude --bg` started it, and the script attaches.
        title("claude", &mut cx);
        assert_eq!(note(&mut cx).as_deref(), Some("Starting Claude…"));
        show(
            &format!(
                "● An earlier reply.\n\n{RULE}\n❯\n{RULE}\n  Session is starting — showing its transcript until it appears. Ctrl+Z to detach\n"
            ),
            &terminal,
            &mut cx,
        );
        assert_eq!(note(&mut cx).as_deref(), Some("Starting Claude…"));
        // A message sent meanwhile says that it waits.
        cx.simulate_input("hello");
        cx.simulate_keystrokes("enter");
        cx.executor().advance_clock(Duration::from_millis(1200));
        cx.run_until_parked();
        assert_eq!(note(&mut cx).as_deref(), Some("Waiting for Claude…"));
        // The folder trust check has the question's note.
        let trust = "Quick safety check: Is this a project you\ncreated or one you trust?\n\n❯ No, exit\n  Yes, I trust this folder\n\nEnter to confirm · Esc to cancel\n";
        show(trust, &terminal, &mut cx);
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        assert_eq!(note(&mut cx).as_deref(), Some("Claude asks before it starts"));
        show(
            &prompt("⏵⏵ bypass permissions on (shift+tab to cycle)"),
            &terminal,
            &mut cx,
        );
        assert_eq!(note(&mut cx), None);
        // Claude's screen goes empty as it draws again: it has started.
        show("\n", &terminal, &mut cx);
        assert_eq!(note(&mut cx), None);
    }

    /// The box of a tab made while its script already starts Claude, as
    /// one whose project took long to show its terminal panel.
    #[gpui::test]
    async fn a_box_made_while_the_script_starts_claude_says_so(cx: &mut TestAppContext) {
        let (first, terminal, view, mut cx) = open_box(cx).await;
        terminal.update(&mut cx, |terminal, cx| {
            terminal.write_output(
                format!("\x1b]0;{}\x07", crate::remote::STARTING_TITLE).as_bytes(),
                cx,
            )
        });
        cx.executor().advance_clock(Duration::from_millis(200));
        cx.run_until_parked();
        let input = cx.update(|window, cx| {
            let context = &first.read(cx).context;
            ClaudeInput::attach(
                InputContext {
                    workspace: context.workspace.clone(),
                    project: context.project.clone(),
                    terminal: terminal.clone(),
                    terminal_view: view.downgrade(),
                    store: context.store.clone(),
                    host: None,
                    cwd: context.cwd.clone(),
                    preview: false,
                    session_id: Rc::new(|_| None),
                    agent: Rc::new(|_| claude_sessions::Agent::Claude),
                    reopen: Rc::new(|_, _| {}),
                },
                window,
                cx,
            )
            .unwrap()
        });
        cx.update(|window, cx| {
            assert_eq!(
                input.read(cx).note_text(window, cx).as_deref(),
                Some("Starting Claude…")
            )
        });
    }

    /// A message that waits for Claude's input row says so once it waited
    /// a second: in a tab opened a moment ago the wait is over sooner, and
    /// the note with the message's row made the box taller and back.
    #[gpui::test]
    async fn a_message_says_that_it_waits_after_a_second(cx: &mut TestAppContext) {
        let (input, terminal, _view, mut cx) = open_box(cx).await;
        cx.simulate_input("hello");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        for _ in 0..6 {
            cx.executor().advance_clock(Duration::from_millis(100));
            cx.run_until_parked();
        }
        input.read_with(&cx, |input, _| {
            assert!(input.sending.is_some());
            assert!(input.send_note.is_none());
        });
        for _ in 0..6 {
            cx.executor().advance_clock(Duration::from_millis(100));
            cx.run_until_parked();
        }
        input.read_with(&cx, |input, _| {
            assert_eq!(
                input.send_note.as_ref().map(|note| note.text.as_ref()),
                Some("Waiting for Claude…")
            );
        });
        show(
            &prompt("⏵⏵ bypass permissions on (shift+tab to cycle)"),
            &terminal,
            &mut cx,
        );
        cx.executor().advance_clock(Duration::from_secs(1));
        cx.run_until_parked();
        let sent = sent(&terminal, &mut cx);
        assert_eq!(sent.first().map(String::as_str), Some("hello "), "{sent:?}");
    }

    #[gpui::test]
    async fn a_tab_attaching_to_a_running_session_waits_for_claude_to_draw(
        cx: &mut TestAppContext,
    ) {
        let (input, terminal, _view, mut cx) = open_box(cx).await;
        // A tab that attaches to a session that runs: `claude attach` takes
        // long to start on a cold host, and draws nothing until then.
        input.update(&mut cx, |input, _| input.prompt_seen = true);
        cx.simulate_input("hello");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        for _ in 0..15 {
            cx.executor().advance_clock(Duration::from_secs(1));
            cx.run_until_parked();
        }
        input.read_with(&cx, |input, cx| {
            assert!(input.sending.is_some(), "{:?}", input.flash);
            assert!(input.message_editor.read(cx).is_empty(cx));
        });
        show(
            &prompt("⏵⏵ bypass permissions on (shift+tab to cycle)"),
            &terminal,
            &mut cx,
        );
        cx.executor().advance_clock(Duration::from_secs(2));
        cx.run_until_parked();
        let sent = sent(&terminal, &mut cx);
        assert_eq!(sent.first().map(String::as_str), Some("hello "), "{sent:?}");
    }

    #[gpui::test]
    async fn a_command_sent_to_the_preview_gets_no_menu_keys(cx: &mut TestAppContext) {
        let (_input, terminal, _view, mut cx) = open_tab(true, cx).await;
        let preview =
            format!("● Done.\n{RULE}\n❯ \n{RULE}\n  Claude starts when you send a message\n");
        show(&preview, &terminal, &mut cx);
        cx.simulate_input("/model");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        cx.executor().advance_clock(MENU_KEY_GAP * 4);
        cx.run_until_parked();
        // zsh's input takes Escape and Enter as Alt+Enter, a new line.
        assert_eq!(sent(&terminal, &mut cx), ["/model", "\r"]);
    }

    #[gpui::test]
    async fn a_message_that_comes_back_leaves_the_keys_where_you_put_them(
        cx: &mut TestAppContext,
    ) {
        let (input, terminal, view, mut cx) = open_box(cx).await;
        show(
            &prompt("⏵⏵ bypass permissions on (shift+tab to cycle)"),
            &terminal,
            &mut cx,
        );
        show("● Working on something\n", &terminal, &mut cx);
        // The box gave the keys to what Claude showed; you take them back to
        // the box with Ctrl+G and send a message.
        cx.update(|window, cx| {
            view.read(cx).terminal_focus_handle().focus(window, cx);
        });
        input.update(&mut cx, |input, _| input.moved_focus = true);
        cx.run_until_parked();
        cx.dispatch_action(ToggleInputFocus);
        cx.run_until_parked();
        cx.update(|window, cx| {
            assert!(input.read(cx).message_editor.focus_handle(cx).is_focused(window));
        });
        cx.simulate_input("hello");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        // You give the keys to the terminal while the message waits.
        cx.dispatch_action(ToggleInputFocus);
        cx.run_until_parked();
        cx.executor().advance_clock(READY_TIMEOUT + Duration::from_secs(2));
        cx.run_until_parked();
        cx.update(|window, cx| {
            assert_eq!(input.read(cx).message_editor.read(cx).text(cx), "hello");
            assert!(view.read(cx).terminal_is_focused(window));
        });
    }

    #[gpui::test]
    async fn the_list_of_sessions_after_a_stop_elsewhere_says_so(cx: &mut TestAppContext) {
        let (input, terminal, _view, mut cx) = open_box(cx).await;
        show(
            &prompt("⏵⏵ bypass permissions on (shift+tab to cycle)"),
            &terminal,
            &mut cx,
        );
        // `claude stop` elsewhere: Claude ends the conversation first, then
        // shows its list; both are screens the box doesn't know.
        show(
            &format!(
                "❯ say only OK\n{RULE}\n❯\nResume this session with:\nclaude --resume 4dab8de8-828d-4a71-9a94-f34a71b05e42\n"
            ),
            &terminal,
            &mut cx,
        );
        show(
            &format!(
                " ∙ say only OK  stopped  12s\n{RULE}\n❯ describe a task for a new session\n{RULE}\n  That session was stopped — back to the list\n"
            ),
            &terminal,
            &mut cx,
        );
        cx.update(|window, cx| {
            input.read(cx).message_editor.focus_handle(cx).focus(window, cx);
        });
        cx.run_until_parked();
        cx.update(|window, cx| {
            let note = input.read(cx).note(window, cx).map(|note| note.text);
            assert_eq!(note.as_deref(), Some("Claude lists its sessions"));
        });
    }

    #[gpui::test]
    async fn claudes_list_of_sessions_says_what_typing_there_does(cx: &mut TestAppContext) {
        let (input, terminal, _view, mut cx) = open_box(cx).await;
        show(
            &prompt("⏵⏵ bypass permissions on (shift+tab to cycle)"),
            &terminal,
            &mut cx,
        );
        let list = format!(
            "Background sessions\n  ● say only OK  idle\n{RULE}\n❯ describe a task for a new session\n{RULE}\n  enter to return · space to reply · ctrl+x to delete · ? for shortcuts\n"
        );
        show(&list, &terminal, &mut cx);
        cx.update(|window, cx| {
            input.read(cx).message_editor.focus_handle(cx).focus(window, cx);
        });
        cx.run_until_parked();
        cx.update(|window, cx| {
            let note = input.read(cx).note(window, cx).map(|note| note.text);
            assert_eq!(note.as_deref(), Some("Claude lists its sessions"));
        });
    }

    #[gpui::test]
    async fn a_typed_command_that_takes_an_input_goes_as_typed(cx: &mut TestAppContext) {
        let (input, terminal, _view, mut cx) = open_box(cx).await;
        let idle = prompt("⏵⏵ bypass permissions on (shift+tab to cycle)");
        show(&idle, &terminal, &mut cx);
        input.update(&mut cx, |input, _| {
            input.session_capabilities.write().set_available_commands(vec![
                acp::AvailableCommand::new("clear", "Clear the conversation"),
                acp::AvailableCommand::new("cd", "Move this session to a new working directory")
                    .input(acp::AvailableCommandInput::Unstructured(
                        acp::UnstructuredCommandInput::new("<path>"),
                    )),
            ])
        });
        cx.simulate_input("/cd");
        cx.run_until_parked();
        let menu = input.read_with(&cx, |input, cx| {
            input
                .message_editor
                .read(cx)
                .editor()
                .read(cx)
                .has_visible_completions_menu()
        });
        assert!(menu, "the menu shows");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        cx.executor().advance_clock(MENU_KEY_GAP * 2);
        cx.run_until_parked();
        assert_eq!(sent(&terminal, &mut cx).first().map(String::as_str), Some("/cd"));
        input.read_with(&cx, |input, cx| {
            assert_eq!(input.message_editor.read(cx).text(cx), "")
        });
    }

    #[gpui::test]
    async fn a_message_the_preview_didnt_read_comes_back(cx: &mut TestAppContext) {
        let (input, terminal, _view, mut cx) = open_tab(true, cx).await;
        let preview =
            format!("● Done.\n{RULE}\n❯ \n{RULE}\n  Claude starts when you send a message\n");
        show(&preview, &terminal, &mut cx);
        cx.simulate_input("hello");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert_eq!(sent(&terminal, &mut cx), ["hello", "\r"]);
        // A resize of the tab made the script read the message as the
        // terminal's answer to where its cursor is.
        cx.executor().advance_clock(PREVIEW_READ_TIMEOUT);
        cx.run_until_parked();
        input.read_with(&cx, |input, cx| {
            assert_eq!(input.message_editor.read(cx).text(cx), "hello");
            assert!(!input.preview_sent);
        });
        // The next Enter sends it to the preview again, which reads it.
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert_eq!(sent(&terminal, &mut cx), ["hello", "\r"]);
        terminal.update(&mut cx, |terminal, cx| {
            terminal.write_output(b"\x1b]0;claude\x07", cx)
        });
        cx.run_until_parked();
        cx.executor().advance_clock(PREVIEW_READ_TIMEOUT);
        cx.run_until_parked();
        input.read_with(&cx, |input, cx| {
            assert!(input.message_editor.read(cx).is_empty(cx));
            assert!(input.preview_sent);
        });
    }

    #[gpui::test]
    async fn a_message_typed_ahead_into_a_preview_waits_for_its_script(cx: &mut TestAppContext) {
        let (input, terminal, _view, mut cx) = open_tab(true, cx).await;
        // The new tab's shell, before the preview's script drew anything:
        // the terminal sends no bracketed paste then, and the script's input
        // would take the message's first line for all of it.
        show("~ % \n", &terminal, &mut cx);
        cx.simulate_input("first line");
        cx.simulate_keystrokes("shift-enter");
        cx.simulate_input("second line");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        cx.executor().advance_clock(Duration::from_secs(2));
        cx.run_until_parked();
        assert!(sent(&terminal, &mut cx).is_empty());
        // The script draws its input row with its hint: the message goes, in
        // one piece.
        let preview =
            format!("● Done.\n{RULE}\n❯ \n{RULE}\n  Claude starts when you send a message\n");
        show(&preview, &terminal, &mut cx);
        for _ in 0..5 {
            cx.executor().advance_clock(Duration::from_millis(100));
            cx.run_until_parked();
        }
        let sent_now = sent(&terminal, &mut cx);
        assert!(
            sent_now.first().is_some_and(|text| text.contains("first line")
                && text.contains("second line")),
            "{sent_now:?}"
        );
        terminal.update(&mut cx, |terminal, cx| {
            terminal.write_output(b"\x1b]0;claude\x07", cx)
        });
        cx.run_until_parked();
        cx.executor().advance_clock(PREVIEW_READ_TIMEOUT * 2);
        cx.run_until_parked();
        input.read_with(&cx, |input, cx| {
            assert!(input.message_editor.read(cx).is_empty(cx));
            assert!(input.preview_sent);
        });
    }

    #[gpui::test]
    async fn the_previews_message_is_the_draft_until_claude_started_with_it(
        cx: &mut TestAppContext,
    ) {
        let (input, terminal, _view, mut cx) = open_tab(true, cx).await;
        let preview =
            format!("● Done.\n{RULE}\n❯ \n{RULE}\n  Claude starts when you send a message\n");
        show(&preview, &terminal, &mut cx);
        cx.simulate_input("hello there");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert_eq!(sent(&terminal, &mut cx).first().map(String::as_str), Some("hello there"));
        let draft_text = |input: &ClaudeInput, cx: &App| {
            let draft: serde_json::Value =
                serde_json::from_str(&input.draft_payload(cx).unwrap_or_default())
                    .unwrap_or_default();
            draft["blocks"].to_string()
        };
        // Not read yet: a quit or a closed tab keeps it, also after another
        // window's box of the session saved over the draft.
        input.read_with(&cx, |input, cx| {
            assert!(draft_text(input, cx).contains("hello there"), "{}", draft_text(input, cx))
        });
        cx.update(|_, cx| {
            cx.default_global::<LatestDrafts>()
                .0
                .insert("other-window".to_string(), Some("{}".to_string()));
        });
        input.read_with(&cx, |input, cx| {
            // As after the box saved it.
            input.draft_changed.store(false, Ordering::Relaxed);
            assert!(input.saves_on_close_for("other-window", cx))
        });
        // The script read it (its title) and looks for an old background
        // job: Claude doesn't have it yet, and a quit now keeps it.
        terminal.update(&mut cx, |terminal, cx| {
            terminal.write_output(b"\x1b]0;claude\x07", cx)
        });
        cx.run_until_parked();
        cx.executor().advance_clock(Duration::from_millis(200));
        cx.run_until_parked();
        input.read_with(&cx, |input, cx| {
            assert!(draft_text(input, cx).contains("hello there"), "{}", draft_text(input, cx));
        });
        // The script gave it to the Claude it started: a quit now doesn't
        // bring it back, which would send it twice.
        terminal.update(&mut cx, |terminal, cx| {
            terminal.write_output(format!("\x1b]0;{PREVIEW_SENT_TITLE}\x07").as_bytes(), cx)
        });
        cx.run_until_parked();
        cx.executor().advance_clock(Duration::from_millis(200));
        cx.run_until_parked();
        input.read_with(&cx, |input, cx| {
            assert!(!draft_text(input, cx).contains("hello there"), "{}", draft_text(input, cx));
        });
        // Claude's input row shows: it started with the message.
        show(&prompt("⏵⏵ bypass permissions on (shift+tab to cycle)"), &terminal, &mut cx);
        cx.executor().advance_clock(SCREEN_SETTLE * 2);
        cx.run_until_parked();
        input.read_with(&cx, |input, cx| {
            assert!(!input.context.preview);
            assert!(!draft_text(input, cx).contains("hello there"), "{}", draft_text(input, cx))
        });
    }

    #[gpui::test]
    async fn a_message_the_preview_read_stays_read_once_claude_retitles_the_tab(
        cx: &mut TestAppContext,
    ) {
        let (input, terminal, _view, mut cx) = open_tab(true, cx).await;
        let preview =
            format!("● Done.\n{RULE}\n❯ \n{RULE}\n  Claude starts when you send a message\n");
        show(&preview, &terminal, &mut cx);
        cx.simulate_input("hello");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert_eq!(sent(&terminal, &mut cx), ["hello", "\r"]);
        // The script read it and started Claude, which titles the tab
        // before its input row shows, as behind a trust question.
        terminal.update(&mut cx, |terminal, cx| {
            terminal.write_output(b"\x1b]0;claude\x07\x1b]0;\xe2\x9c\xb3 Claude Code\x07", cx)
        });
        cx.run_until_parked();
        cx.executor().advance_clock(PREVIEW_READ_TIMEOUT * 2);
        cx.run_until_parked();
        input.read_with(&cx, |input, cx| {
            assert!(input.message_editor.read(cx).is_empty(cx));
            assert!(input.preview_sent);
        });
    }

    #[gpui::test]
    async fn a_message_comes_back_when_the_previews_claude_doesnt_start(
        cx: &mut TestAppContext,
    ) {
        let (input, terminal, _view, mut cx) = open_tab(true, cx).await;
        let preview =
            format!("● Done.\n{RULE}\n❯ \n{RULE}\n  Claude starts when you send a message\n");
        show(&preview, &terminal, &mut cx);
        cx.simulate_input("hello");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert_eq!(sent(&terminal, &mut cx), ["hello", "\r"]);
        terminal.update(&mut cx, |terminal, cx| {
            terminal.write_output(b"\x1b]0;claude\x07", cx)
        });
        cx.executor().advance_clock(Duration::from_secs(1));
        cx.run_until_parked();
        // The script counts the message as sent before `claude --bg` runs.
        terminal.update(&mut cx, |terminal, cx| {
            terminal.write_output(format!("\x1b]0;{PREVIEW_SENT_TITLE}\x07").as_bytes(), cx)
        });
        cx.executor().advance_clock(Duration::from_millis(200));
        cx.run_until_parked();
        input.read_with(&cx, |input, _| assert!(input.preview_read));
        // `claude --bg` failed: the script says so, titles the tab so, and
        // waits for the message again.
        terminal.update(&mut cx, |terminal, cx| {
            terminal.write_output(
                format!("\x1b]0;{PREVIEW_NOT_STARTED_TITLE}\x07").as_bytes(),
                cx,
            )
        });
        show(
            &format!(
                "● Done.\n{RULE}\n❯ hello\nClaude couldn't start in the background: no network\n{RULE}\n❯ \n{RULE}\n  Claude starts when you send a message\n"
            ),
            &terminal,
            &mut cx,
        );
        cx.executor().advance_clock(Duration::from_secs(1));
        cx.run_until_parked();
        input.read_with(&cx, |input, cx| {
            assert_eq!(input.message_editor.read(cx).text(cx), "hello");
            assert!(!input.preview_sent);
        });
        // Enter brings it to the preview again.
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert_eq!(sent(&terminal, &mut cx), ["hello", "\r"]);
    }

    #[gpui::test]
    async fn the_previews_message_goes_again_without_what_you_typed_since(
        cx: &mut TestAppContext,
    ) {
        let (input, terminal, _view, mut cx) = open_tab(true, cx).await;
        let preview =
            format!("● Done.\n{RULE}\n❯ \n{RULE}\n  Claude starts when you send a message\n");
        show(&preview, &terminal, &mut cx);
        cx.simulate_input("hello");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert_eq!(sent(&terminal, &mut cx), ["hello", "\r"]);
        terminal.update(&mut cx, |terminal, cx| {
            terminal.write_output(b"\x1b]0;claude\x07", cx)
        });
        // The session runs in the background already, which `claude attach`
        // opens without the message.
        show(
            &format!(
                "● Done.\n{RULE}\n❯ hello\nClaude Code still has this session in the background, so it opens there; your message goes once it shows.\n"
            ),
            &terminal,
            &mut cx,
        );
        cx.simulate_input("next one");
        show(
            &prompt("⏵⏵ bypass permissions on (shift+tab to cycle)"),
            &terminal,
            &mut cx,
        );
        cx.executor().advance_clock(Duration::from_millis(500));
        cx.run_until_parked();
        assert_eq!(sent(&terminal, &mut cx), ["hello ", "\r"]);
        input.read_with(&cx, |input, cx| {
            assert_eq!(input.message_editor.read(cx).text(cx), "next one")
        });
        // That was the preview's message going to Claude by itself, from
        // what the preview got, without the box: what you typed stays as it
        // is and doesn't go.
        cx.executor().advance_clock(Duration::from_secs(2));
        cx.run_until_parked();
        assert!(sent(&terminal, &mut cx).is_empty());
        input.read_with(&cx, |input, cx| {
            assert_eq!(input.message_editor.read(cx).text(cx), "next one");
            assert!(input.pending.is_none());
        });
    }

    #[gpui::test]
    async fn the_previews_message_waiting_to_go_again_is_kept_as_the_draft(
        cx: &mut TestAppContext,
    ) {
        let (input, terminal, _view, mut cx) = open_tab(true, cx).await;
        let preview =
            format!("● Done.\n{RULE}\n❯ \n{RULE}\n  Claude starts when you send a message\n");
        show(&preview, &terminal, &mut cx);
        cx.simulate_input("/compact");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        cx.executor().advance_clock(Duration::from_secs(1));
        cx.run_until_parked();
        terminal.update(&mut cx, |terminal, cx| {
            terminal.write_output(b"\x1b]0;claude\x07", cx)
        });
        show(
            &format!(
                "● Done.\n{RULE}\n❯ /compact\nClaude Code still has this session in the background, so it opens there; your message goes once it shows.\n"
            ),
            &terminal,
            &mut cx,
        );
        input.update(&mut cx, |input, _| {
            input.draft_changed.store(false, Ordering::Relaxed)
        });
        // Another window started the session, which works: the command
        // waits until Claude is done.
        show(
            &format!(
                "✻ Working… (3s)\n{}",
                prompt("⏵⏵ bypass permissions on · esc to interrupt")
            ),
            &terminal,
            &mut cx,
        );
        cx.executor().advance_clock(Duration::from_secs(1));
        cx.run_until_parked();
        input.read_with(&cx, |input, _| {
            assert!(input.pending.is_some());
            assert!(input.draft_changed.load(Ordering::Relaxed));
        });
    }

    #[gpui::test]
    async fn a_conversation_quoting_the_previews_note_sends_the_message_once(
        cx: &mut TestAppContext,
    ) {
        let (_input, terminal, _view, mut cx) = open_tab(true, cx).await;
        // A session about this sidebar, whose conversation has the words of
        // the preview's note.
        let preview = format!(
            "● The preview prints \"your message goes once it shows\" then.\n{RULE}\n❯ \n{RULE}\n  Claude starts when you send a message\n"
        );
        show(&preview, &terminal, &mut cx);
        cx.simulate_input("hello");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert_eq!(sent(&terminal, &mut cx), ["hello", "\r"]);
        terminal.update(&mut cx, |terminal, cx| {
            terminal.write_output(b"\x1b]0;claude\x07", cx)
        });
        show(
            &format!(
                "● The preview prints \"your message goes once it shows\" then.\n{RULE}\n❯ hello\n"
            ),
            &terminal,
            &mut cx,
        );
        // `claude --bg` started the session with the message, and Claude's
        // input row shows.
        terminal.update(&mut cx, |terminal, cx| {
            terminal.write_output(format!("\x1b]0;{PREVIEW_SENT_TITLE}\x07").as_bytes(), cx)
        });
        cx.executor().advance_clock(Duration::from_millis(200));
        cx.run_until_parked();
        show(
            &prompt("⏵⏵ bypass permissions on (shift+tab to cycle)"),
            &terminal,
            &mut cx,
        );
        cx.executor().advance_clock(Duration::from_secs(3));
        cx.run_until_parked();
        assert!(sent(&terminal, &mut cx).is_empty());
    }

    #[gpui::test]
    async fn the_previews_message_goes_again_when_its_script_opens_an_old_session(
        cx: &mut TestAppContext,
    ) {
        let (input, terminal, _view, mut cx) = open_tab(true, cx).await;
        let preview =
            format!("● Done.\n{RULE}\n❯ \n{RULE}\n  Claude starts when you send a message\n");
        show(&preview, &terminal, &mut cx);
        cx.simulate_input("hello");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert_eq!(sent(&terminal, &mut cx), ["hello", "\r"]);
        terminal.update(&mut cx, |terminal, cx| {
            terminal.write_output(b"\x1b]0;claude\x07", cx)
        });
        cx.executor().advance_clock(Duration::from_millis(200));
        cx.run_until_parked();
        // The script opens an old background session, which takes no
        // message; the box missed its note, which `claude attach` covered,
        // but the title tells.
        terminal.update(&mut cx, |terminal, cx| {
            terminal.write_output(format!("\x1b]0;{PREVIEW_ATTACH_TITLE}\x07").as_bytes(), cx)
        });
        cx.executor().advance_clock(Duration::from_millis(200));
        cx.run_until_parked();
        input.read_with(&cx, |input, _| {
            assert_eq!(input.resend_preview_message.as_deref(), Some("hello"))
        });
        // Claude gives its own title, which tells nothing, and its input row
        // shows: the message goes to Claude.
        terminal.update(&mut cx, |terminal, cx| {
            terminal.write_output(b"\x1b]0;\xe2\x9c\xb3 Claude Code\x07", cx)
        });
        show(
            &prompt("⏵⏵ bypass permissions on (shift+tab to cycle)"),
            &terminal,
            &mut cx,
        );
        cx.executor().advance_clock(Duration::from_secs(3));
        cx.run_until_parked();
        let sent = sent(&terminal, &mut cx);
        assert!(sent.iter().any(|text| text.contains("hello")), "{sent:?}");
    }

    #[gpui::test]
    async fn a_message_whose_handoff_wasnt_seen_comes_back_into_the_box(
        cx: &mut TestAppContext,
    ) {
        let (input, terminal, _view, mut cx) = open_tab(true, cx).await;
        let preview =
            format!("● Done.\n{RULE}\n❯ \n{RULE}\n  Claude starts when you send a message\n");
        show(&preview, &terminal, &mut cx);
        cx.simulate_input("hello");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert_eq!(sent(&terminal, &mut cx), ["hello", "\r"]);
        terminal.update(&mut cx, |terminal, cx| {
            terminal.write_output(b"\x1b]0;claude\x07", cx)
        });
        cx.executor().advance_clock(Duration::from_millis(200));
        cx.run_until_parked();
        // Claude's own title and its input row show, and none of the
        // script's titles for the message was seen, as with Zed busy
        // meanwhile: whether Claude has it isn't known, so it comes back
        // into the box and doesn't go.
        terminal.update(&mut cx, |terminal, cx| {
            terminal.write_output(b"\x1b]0;\xe2\x9c\xb3 Claude Code\x07", cx)
        });
        cx.executor().advance_clock(Duration::from_millis(200));
        cx.run_until_parked();
        show(
            &prompt("⏵⏵ bypass permissions on (shift+tab to cycle)"),
            &terminal,
            &mut cx,
        );
        cx.executor().advance_clock(Duration::from_secs(3));
        cx.run_until_parked();
        assert!(sent(&terminal, &mut cx).is_empty());
        input.read_with(&cx, |input, cx| {
            assert!(!input.context.preview);
            assert_eq!(input.message_editor.read(cx).text(cx), "hello");
        });
    }

    #[gpui::test]
    async fn a_message_that_comes_back_from_an_old_session_is_in_the_draft_once(
        cx: &mut TestAppContext,
    ) {
        let (input, terminal, _view, mut cx) = open_tab(true, cx).await;
        let preview =
            format!("● Done.\n{RULE}\n❯ \n{RULE}\n  Claude starts when you send a message\n");
        show(&preview, &terminal, &mut cx);
        cx.simulate_input("hello");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        terminal.update(&mut cx, |terminal, cx| {
            terminal.write_output(format!("\x1b]0;{PREVIEW_ATTACH_TITLE}\x07").as_bytes(), cx)
        });
        cx.executor().advance_clock(Duration::from_millis(200));
        cx.run_until_parked();
        // The message comes back into the box, as when the Claude the
        // script opened ended before its input row showed.
        terminal.update(&mut cx, |terminal, cx| {
            terminal.write_output(
                format!("\x1b]0;{PREVIEW_NOT_STARTED_TITLE}\x07").as_bytes(),
                cx,
            )
        });
        cx.executor().advance_clock(Duration::from_secs(1));
        cx.run_until_parked();
        input.read_with(&cx, |input, cx| {
            assert_eq!(input.message_editor.read(cx).text(cx), "hello");
            assert_eq!(input.resend_preview_message, None);
            let draft: serde_json::Value =
                serde_json::from_str(&input.draft_payload(cx).unwrap_or_default())
                    .unwrap_or_default();
            assert_eq!(draft["blocks"].to_string().matches("hello").count(), 1, "{draft}");
        });
    }

    #[gpui::test]
    async fn the_keys_come_back_when_claudes_list_of_sessions_shows(cx: &mut TestAppContext) {
        let (input, terminal, view, mut cx) = open_box(cx).await;
        show(
            &prompt("⏵⏵ bypass permissions on (shift+tab to cycle)"),
            &terminal,
            &mut cx,
        );
        cx.update(|window, _| window.activate_window());
        cx.executor().advance_clock(SIZE_CLAIM_DELAY * 2);
        cx.run_until_parked();
        // `claude stop` elsewhere: Claude tells how to resume the session,
        // then lists its sessions.
        let stopped = "❯ /exit\n※ recap: OK (disable recaps in /config)\n──────── 24 word lowercase label ─\n❯\nResume this session with:───────────\nclaude --resume 4dab8de8-828d-4a71-9a94-f34a71b05e42\n";
        show(stopped, &terminal, &mut cx);
        cx.executor().advance_clock(TYPING_PAUSE + SIZE_CLAIM_DELAY);
        cx.run_until_parked();
        let terminal_focused = |cx: &mut VisualTestContext| {
            cx.update(|window, cx| view.read(cx).terminal_is_focused(window))
        };
        assert!(terminal_focused(&mut cx), "the keys went to what showed");
        let list = format!(
            "Background sessions\n  ● say only OK  stopped\n{RULE}\n❯ describe a task for a new session\n{RULE}\n  That session was stopped — back to the list\n"
        );
        show(&list, &terminal, &mut cx);
        assert!(!terminal_focused(&mut cx));
        cx.update(|window, cx| {
            assert!(
                input
                    .read(cx)
                    .message_editor
                    .focus_handle(cx)
                    .is_focused(window)
            )
        });
    }

    #[gpui::test]
    async fn a_message_sent_at_once_stays_out_of_the_box(cx: &mut TestAppContext) {
        let (input, terminal, _view, mut cx) = open_box(cx).await;
        show(
            &format!(
                "✻ Flowing… (3s)\n{}",
                prompt("⏵⏵ bypass permissions on · esc to interrupt")
            ),
            &terminal,
            &mut cx,
        );
        cx.simulate_input("say only CSE");
        input.update_in(&mut cx, |input, window, cx| input.send(true, window, cx));
        cx.run_until_parked();
        assert_eq!(sent(&terminal, &mut cx), ["\x1b"]);
        show(
            &prompt("⏵⏵ bypass permissions on (shift+tab to cycle)"),
            &terminal,
            &mut cx,
        );
        cx.executor().advance_clock(Duration::from_millis(500));
        cx.run_until_parked();
        assert_eq!(sent(&terminal, &mut cx), ["say only CSE ", "\r"]);
        // The message on its way shows in Claude's input row for a moment.
        show(
            &format!(
                "{RULE}\n❯ say only CSE\n{RULE}\n  ⏵⏵ bypass permissions on (shift+tab to cycle)\n"
            ),
            &terminal,
            &mut cx,
        );
        input.read_with(&cx, |input, cx| {
            assert!(
                input.message_editor.read(cx).is_empty(cx),
                "the box stays empty"
            )
        });
    }

    #[gpui::test]
    async fn a_question_that_just_came_gets_no_message(cx: &mut TestAppContext) {
        let (_input, terminal, _view, mut cx) = open_box(cx).await;
        show(
            &prompt("⏸ manual mode on · esc to interrupt"),
            &terminal,
            &mut cx,
        );
        cx.simulate_input("also say HELLO");
        sent(&terminal, &mut cx);
        // The question is on the screen, but hasn't lasted long enough to
        // count yet.
        terminal.update(&mut cx, |terminal, cx| {
            terminal.write_output(b"\x1b[2J\x1b[H", cx);
            terminal.write_output(
                "Do you want to create note.txt?\n❯ 1. Yes\n  2. No\n\nEsc to cancel\n".as_bytes(),
                cx,
            );
        });
        cx.run_until_parked();
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert!(
            sent(&terminal, &mut cx).is_empty(),
            "the question got no answer"
        );
        cx.executor().advance_clock(SCREEN_SETTLE * 2);
        cx.run_until_parked();
        assert!(sent(&terminal, &mut cx).is_empty());
        show(
            &prompt("⏸ manual mode on · esc to interrupt"),
            &terminal,
            &mut cx,
        );
        cx.executor().advance_clock(Duration::from_millis(200));
        cx.run_until_parked();
        assert_eq!(sent(&terminal, &mut cx), ["also say HELLO ", "\r"]);
    }

    #[gpui::test]
    async fn a_question_takes_the_focus_while_the_box_is_idle(cx: &mut TestAppContext) {
        let (input, terminal, view, mut cx) = open_box(cx).await;
        show(
            &prompt("⏵⏵ bypass permissions on (shift+tab to cycle) · ← for agents"),
            &terminal,
            &mut cx,
        );
        cx.executor().advance_clock(TYPING_PAUSE);
        show(
            &format!(
                "Which color?\n❯ 1. red\n  2. blue\n{RULE}\n  3. Chat about this\nEnter to select · ↑/↓ to navigate · Esc to cancel\n"
            ),
            &terminal,
            &mut cx,
        );
        // Right after the terminal got the rows the box hides, the box waits
        // for Claude to draw for them.
        cx.executor().advance_clock(SIZE_CLAIM_DELAY);
        cx.run_until_parked();
        cx.update(|window, cx| {
            assert!(
                view.read(cx).terminal_is_focused(window),
                "the question has the keys"
            );
            assert_eq!(view.read(cx).bottom_clip().hidden_rows, 0);
        });
        show(
            &prompt("⏵⏵ bypass permissions on (shift+tab to cycle) · ← for agents"),
            &terminal,
            &mut cx,
        );
        cx.update(|window, cx| {
            assert!(
                input
                    .read(cx)
                    .message_editor
                    .focus_handle(cx)
                    .is_focused(window)
            );
        });

        // While you write, the focus stays.
        cx.simulate_input("half a thought");
        show(
            &format!(
                "Which color?\n❯ 1. red\n  2. blue\n{RULE}\n  3. Chat about this\nEnter to select · ↑/↓ to navigate · Esc to cancel\n"
            ),
            &terminal,
            &mut cx,
        );
        cx.update(|window, cx| {
            assert!(
                input
                    .read(cx)
                    .message_editor
                    .focus_handle(cx)
                    .is_focused(window)
            );
        });
        // And Enter waits for Claude's input row.
        sent(&terminal, &mut cx);
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert!(sent(&terminal, &mut cx).is_empty());
        show(
            &prompt("⏵⏵ bypass permissions on (shift+tab to cycle) · ← for agents"),
            &terminal,
            &mut cx,
        );
        cx.executor().advance_clock(Duration::from_millis(200));
        cx.run_until_parked();
        assert_eq!(sent(&terminal, &mut cx), ["half a thought ", "\r"]);
    }

    const QUESTION: &str = "Which color?\n❯ 1. red\n  2. blue\n────────────────────────────────────────────────────────\n  3. Chat about this\nEnter to select · ↑/↓ to navigate · Esc to cancel\n";

    /// A question that had the keys when you left its tab, as for another
    /// session's row, has them again when you come back with a click on
    /// its row, which gives the tab's box the keys: the arrows and Enter
    /// you press next answer it. One you left for the box yourself keeps
    /// the keys there. Until 2026-11-21 the keys came back to the box,
    /// whose Enter went to Claude; since that Enter only hands the keys
    /// over, the Enter after the click answered nothing (twice in two
    /// runs of `nav_scenarios.py` that day).
    #[gpui::test]
    async fn a_question_that_had_the_keys_has_them_again_when_you_come_back(
        cx: &mut TestAppContext,
    ) {
        let (input, terminal, view, mut cx) = open_box(cx).await;
        show(
            &prompt("⏵⏵ bypass permissions on (shift+tab to cycle) · ← for agents"),
            &terminal,
            &mut cx,
        );
        cx.executor().advance_clock(TYPING_PAUSE);
        show(QUESTION, &terminal, &mut cx);
        cx.executor().advance_clock(SIZE_CLAIM_DELAY);
        cx.run_until_parked();
        cx.update(|window, cx| assert!(view.read(cx).terminal_is_focused(window)));
        // Another session's tab comes in front and takes the keys.
        let pane = cx.update(|window, cx| {
            let workspace = input.read(cx).context.workspace.upgrade().unwrap();
            let project = input.read(cx).context.project.downgrade();
            let other_terminal = cx.new(|cx| {
                terminal::TerminalBuilder::new_display_only(
                    CursorShape::default(),
                    AlternateScroll::On,
                    None,
                    0,
                    cx.background_executor(),
                    PathStyle::local(),
                )
                .subscribe(cx)
            });
            let other = cx.new(|cx| {
                TerminalView::new(other_terminal, workspace.downgrade(), None, project, window, cx)
            });
            let pane = workspace.read(cx).active_pane().clone();
            pane.update(cx, |pane, cx| {
                pane.add_item(Box::new(other), true, true, None, window, cx)
            });
            pane
        });
        let settle = |cx: &mut VisualTestContext| {
            cx.run_until_parked();
            cx.update(|window, cx| {
                let _ = window.draw(cx);
            });
            cx.run_until_parked();
        };
        // A click on the session's row brings its tab forward and gives
        // its box the keys.
        let come_back = |cx: &mut VisualTestContext| {
            cx.update(|window, cx| {
                pane.update(cx, |pane, cx| pane.activate_item(0, true, true, window, cx));
                input.read(cx).message_editor.focus_handle(cx).focus(window, cx);
            });
        };
        let leave = |cx: &mut VisualTestContext| {
            cx.update(|window, cx| {
                pane.update(cx, |pane, cx| pane.activate_item(1, true, true, window, cx));
            });
        };
        settle(&mut cx);
        cx.update(|window, cx| assert!(!input.read(cx).has_the_keys(window, cx)));
        come_back(&mut cx);
        settle(&mut cx);
        cx.update(|window, cx| {
            assert!(
                view.read(cx).terminal_is_focused(window),
                "the question has the keys again"
            );
        });

        // Back in the box, as with Ctrl+G: the question is left for the
        // box, also after you went away and came back.
        cx.update(|window, cx| {
            input.read(cx).message_editor.focus_handle(cx).focus(window, cx);
        });
        settle(&mut cx);
        cx.update(|window, cx| assert!(!view.read(cx).terminal_is_focused(window)));
        leave(&mut cx);
        settle(&mut cx);
        come_back(&mut cx);
        settle(&mut cx);
        cx.update(|window, cx| {
            assert!(
                !view.read(cx).terminal_is_focused(window),
                "a question left for the box stays left"
            );
            assert!(
                input
                    .read(cx)
                    .message_editor
                    .focus_handle(cx)
                    .contains_focused(window, cx)
            );
        });
    }

    /// A tab that comes to the front with the tab switch keys, a click on
    /// its title or the switcher gets its question the keys, but you may
    /// type on: the message begun then goes into the box. Only a click on
    /// the session's row, which shows that it asks, is you turning to the
    /// question: what you type after it is the question's. Until
    /// 2026-11-21 any tab that got the keys counted as that, and after
    /// Ctrl+PageUp to a tab behind in which Claude asked, the "2" of a
    /// message begun 0.3 s later picked "2. Yes, and always allow access
    /// to …" (the third review of that day).
    #[gpui::test]
    async fn a_tab_you_switch_to_with_the_keys_guards_its_question(cx: &mut TestAppContext) {
        let (input, terminal, view, mut cx) = open_box(cx).await;
        show(
            &prompt("⏵⏵ bypass permissions on (shift+tab to cycle) · ← for agents"),
            &terminal,
            &mut cx,
        );
        cx.executor().advance_clock(TYPING_PAUSE);
        // Another tab comes in front and takes the keys; Claude asks behind.
        let pane = cx.update(|window, cx| {
            let workspace = input.read(cx).context.workspace.upgrade().unwrap();
            let project = input.read(cx).context.project.downgrade();
            let other_terminal = cx.new(|cx| {
                terminal::TerminalBuilder::new_display_only(
                    CursorShape::default(),
                    AlternateScroll::On,
                    None,
                    0,
                    cx.background_executor(),
                    PathStyle::local(),
                )
                .subscribe(cx)
            });
            let other = cx.new(|cx| {
                TerminalView::new(other_terminal, workspace.downgrade(), None, project, window, cx)
            });
            let pane = workspace.read(cx).active_pane().clone();
            pane.update(cx, |pane, cx| {
                pane.add_item(Box::new(other), true, true, None, window, cx)
            });
            pane
        });
        let settle = |cx: &mut VisualTestContext| {
            cx.run_until_parked();
            cx.update(|window, cx| {
                let _ = window.draw(cx);
            });
            cx.executor().advance_clock(SIZE_CLAIM_DELAY);
            cx.run_until_parked();
        };
        settle(&mut cx);
        show(QUESTION, &terminal, &mut cx);
        settle(&mut cx);
        // The tab switch keys bring the asking tab forward.
        cx.update(|window, cx| {
            pane.update(cx, |pane, cx| pane.activate_item(0, true, true, window, cx));
        });
        settle(&mut cx);
        cx.update(|window, cx| assert!(view.read(cx).terminal_is_focused(window)));
        // The wait above is the tab's size settling; the keys moved now.
        input.update(&mut cx, |input, cx| {
            assert!(input.handed_at.is_some(), "the question is guarded");
            input.handed_at = Some(cx.background_executor().now());
        });
        sent(&terminal, &mut cx);
        cx.simulate_input("2 things to fix");
        cx.run_until_parked();
        assert!(sent(&terminal, &mut cx).is_empty(), "the question got none of it");
        input.read_with(&cx, |input, cx| {
            assert_eq!(input.message_editor.read(cx).text(cx), "2 things to fix")
        });

        // Away again, the box emptied, and back with a click on the row.
        for _ in 0..15 {
            cx.simulate_keystrokes("backspace");
        }
        cx.update(|window, cx| {
            pane.update(cx, |pane, cx| pane.activate_item(1, true, true, window, cx));
        });
        settle(&mut cx);
        input.update(&mut cx, |input, _| input.left_prompt_unseen = true);
        cx.update(|window, cx| {
            input.update(cx, |input, cx| input.note_row_click(cx));
            pane.update(cx, |pane, cx| pane.activate_item(0, true, true, window, cx));
        });
        settle(&mut cx);
        cx.update(|window, cx| assert!(view.read(cx).terminal_is_focused(window)));
        input.read_with(&cx, |input, _| assert!(input.handed_at.is_none()));
        sent(&terminal, &mut cx);
        cx.simulate_input("2");
        cx.run_until_parked();
        assert_eq!(sent(&terminal, &mut cx), ["2"], "the row's click turned to the question");
    }

    /// A question that came while its tab was behind another takes the keys
    /// when you switch to the tab, as it would have with you there. Before
    /// 2026-11-18 they stayed in the box, where Up and Down go through the
    /// messages you sent.
    #[gpui::test]
    async fn a_question_that_came_in_a_tab_behind_takes_the_keys_when_you_switch_to_it(
        cx: &mut TestAppContext,
    ) {
        let (input, terminal, view, mut cx) = open_box(cx).await;
        show(
            &prompt("⏵⏵ bypass permissions on (shift+tab to cycle) · ← for agents"),
            &terminal,
            &mut cx,
        );
        cx.executor().advance_clock(TYPING_PAUSE);
        // Another tab comes in front and takes the keys.
        let pane = cx.update(|window, cx| {
            let workspace = input.read(cx).context.workspace.upgrade().unwrap();
            let project = input.read(cx).context.project.downgrade();
            let other_terminal = cx.new(|cx| {
                terminal::TerminalBuilder::new_display_only(
                    CursorShape::default(),
                    AlternateScroll::On,
                    None,
                    0,
                    cx.background_executor(),
                    PathStyle::local(),
                )
                .subscribe(cx)
            });
            let other = cx.new(|cx| {
                TerminalView::new(other_terminal, workspace.downgrade(), None, project, window, cx)
            });
            let pane = workspace.read(cx).active_pane().clone();
            pane.update(cx, |pane, cx| {
                pane.add_item(Box::new(other), true, true, None, window, cx)
            });
            pane
        });
        cx.run_until_parked();
        cx.update(|window, cx| {
            let _ = window.draw(cx);
            assert!(!input.read(cx).has_the_keys(window, cx));
        });
        show(QUESTION, &terminal, &mut cx);
        cx.executor().advance_clock(SIZE_CLAIM_DELAY);
        cx.run_until_parked();
        cx.update(|window, cx| {
            assert!(!input.read(cx).has_the_keys(window, cx));
            assert_eq!(input.read(cx).screen, Screen::Question);
        });
        // You switch to the tab, which gives its box the keys.
        cx.update(|window, cx| {
            pane.update(cx, |pane, cx| pane.activate_item(0, true, true, window, cx));
        });
        cx.run_until_parked();
        cx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        cx.executor().advance_clock(SIZE_CLAIM_DELAY);
        cx.run_until_parked();
        cx.update(|window, cx| {
            assert!(
                view.read(cx).terminal_is_focused(window),
                "the question has the keys"
            );
            assert_eq!(
                input.read(cx).note_text(window, cx).as_deref(),
                Some("Answering in the terminal")
            );
        });
        // Back in the box, as with Ctrl+G, the keys stay there.
        cx.update(|window, cx| {
            input.read(cx).message_editor.focus_handle(cx).focus(window, cx);
        });
        cx.run_until_parked();
        cx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        cx.executor().advance_clock(SIZE_CLAIM_DELAY);
        cx.run_until_parked();
        cx.update(|window, cx| {
            assert!(
                input
                    .read(cx)
                    .message_editor
                    .focus_handle(cx)
                    .contains_focused(window, cx)
            );
        });
    }

    /// A question that came while the window was in the back takes the keys
    /// when the window comes forward.
    #[gpui::test]
    async fn a_question_that_came_in_a_window_in_the_back_takes_the_keys_when_it_comes_forward(
        cx: &mut TestAppContext,
    ) {
        let (input, terminal, view, mut cx) = open_box(cx).await;
        show(
            &prompt("⏵⏵ bypass permissions on (shift+tab to cycle) · ← for agents"),
            &terminal,
            &mut cx,
        );
        cx.executor().advance_clock(TYPING_PAUSE);
        cx.deactivate_window();
        cx.run_until_parked();
        show(QUESTION, &terminal, &mut cx);
        cx.executor().advance_clock(SIZE_CLAIM_DELAY);
        cx.run_until_parked();
        cx.update(|window, cx| {
            assert!(!view.read(cx).terminal_is_focused(window));
            assert_eq!(input.read(cx).screen, Screen::Question);
        });
        cx.update(|window, _| window.activate_window());
        cx.run_until_parked();
        cx.executor().advance_clock(SIZE_CLAIM_DELAY);
        cx.run_until_parked();
        cx.update(|window, cx| {
            assert!(
                view.read(cx).terminal_is_focused(window),
                "the question has the keys"
            );
        });
    }

    /// A question the tab reads with no input row before it takes the keys
    /// as one that came in its place: Claude asked while the tab watched
    /// the session shown on another Mac, before the tab attached to it, or
    /// while its `ssh` was away. Before 2026-11-19 the keys stayed in the
    /// box in all three, where Up and Down go through the messages you
    /// sent.
    #[gpui::test]
    async fn a_question_the_tab_reads_first_takes_the_keys(cx: &mut TestAppContext) {
        let idle = prompt("⏵⏵ bypass permissions on (shift+tab to cycle) · ← for agents");
        let assert_question_has_the_keys =
            |view: &Entity<TerminalView>, cx: &mut VisualTestContext, case: &str| {
                cx.executor()
                    .advance_clock(SIZE_CLAIM_DELAY + SIZE_CLAIM_HOLD);
                cx.run_until_parked();
                cx.update(|window, cx| {
                    assert!(view.read(cx).terminal_is_focused(window), "{case}");
                });
            };

        // The session shows on another Mac, and Claude asks there.
        let (input, terminal, view, mut cx) = open_box(cx).await;
        show(&idle, &terminal, &mut cx);
        cx.executor().advance_clock(TYPING_PAUSE);
        cx.deactivate_window();
        cx.run_until_parked();
        terminal.update(&mut cx, |terminal, cx| {
            terminal.write_output(
                format!("\x1b]0;{}\x07", crate::remote::WATCHING_TITLE).as_bytes(),
                cx,
            )
        });
        show(
            &format!("{QUESTION}Shown in another tab or on another Mac. Press Enter to show it here."),
            &terminal,
            &mut cx,
        );
        // You come back to this Mac, and the tab's box has the keys.
        cx.update(|window, _| window.activate_window());
        cx.run_until_parked();
        cx.executor().advance_clock(SIZE_CLAIM_DELAY);
        cx.run_until_parked();
        cx.update(|window, cx| {
            assert_eq!(input.read(cx).screen, Screen::Other);
            assert!(!view.read(cx).terminal_is_focused(window));
        });
        // Enter shows it here again, and Claude draws its question.
        terminal.update(&mut cx, |terminal, cx| {
            terminal.write_output(b"\x1b]0;claude\x07", cx)
        });
        show(QUESTION, &terminal, &mut cx);
        assert_question_has_the_keys(&view, &mut cx, "after the tab watched");
        // Claude's input row brings the keys back to the box.
        show(&idle, &terminal, &mut cx);
        cx.update(|window, cx| {
            assert!(input.read(cx).message_editor.focus_handle(cx).is_focused(window));
        });

        // The connection drops, and Claude asks before the tab's `ssh` is
        // back.
        cx.executor().advance_clock(TYPING_PAUSE);
        terminal.update(&mut cx, |terminal, cx| terminal.set_waits_to_respawn(true, cx));
        cx.run_until_parked();
        terminal.update(&mut cx, |terminal, cx| terminal.set_waits_to_respawn(false, cx));
        show(QUESTION, &terminal, &mut cx);
        assert_question_has_the_keys(&view, &mut cx, "after the connection was away");
    }

    #[gpui::test]
    async fn a_question_a_new_tab_attaches_to_takes_the_keys(cx: &mut TestAppContext) {
        let (input, terminal, view, mut cx) = open_box(cx).await;
        // A tab that attaches to a session that runs.
        input.update(&mut cx, |input, _| input.prompt_seen = true);
        show(QUESTION, &terminal, &mut cx);
        cx.executor()
            .advance_clock(SIZE_CLAIM_DELAY + SIZE_CLAIM_HOLD);
        cx.run_until_parked();
        cx.update(|window, cx| {
            assert_eq!(input.read(cx).screen, Screen::Question);
            assert!(view.read(cx).terminal_is_focused(window));
            assert_eq!(
                input.read(cx).note_text(window, cx).as_deref(),
                Some("Answering in the terminal")
            );
        });
    }

    /// A question comes to you once. The tab reads it again, with no input
    /// row of Claude's in between, after its `ssh` started again and after
    /// the session came back from another Mac; from 2026-11-19 until this
    /// rule it then took the keys a second time, out of a box you had gone
    /// back to, where the next digit picked an answer.
    #[gpui::test]
    async fn a_question_read_again_leaves_the_keys_where_they_are(cx: &mut TestAppContext) {
        let (input, terminal, view, mut cx) = open_box(cx).await;
        let idle = prompt("⏵⏵ bypass permissions on (shift+tab to cycle) · ← for agents");
        let box_has_the_keys = |cx: &mut VisualTestContext, case: &str| {
            cx.executor()
                .advance_clock(SIZE_CLAIM_DELAY + SIZE_CLAIM_HOLD);
            cx.run_until_parked();
            cx.update(|window, cx| {
                assert_eq!(input.read(cx).screen, Screen::Question, "{case}");
                assert!(
                    input.read(cx).message_editor.focus_handle(cx).is_focused(window),
                    "{case}"
                );
            });
        };
        show(&idle, &terminal, &mut cx);
        cx.executor().advance_clock(TYPING_PAUSE);
        // Claude asks, the question takes the keys, and you go back to the
        // box, as with Ctrl+G.
        show(QUESTION, &terminal, &mut cx);
        cx.executor()
            .advance_clock(SIZE_CLAIM_DELAY + SIZE_CLAIM_HOLD);
        cx.run_until_parked();
        cx.update(|window, cx| {
            assert!(view.read(cx).terminal_is_focused(window));
            input.read(cx).message_editor.focus_handle(cx).focus(window, cx);
        });
        cx.executor().advance_clock(TYPING_PAUSE);

        // The connection drops and comes back, and Claude draws the
        // question again.
        terminal.update(&mut cx, |terminal, cx| terminal.set_waits_to_respawn(true, cx));
        cx.run_until_parked();
        terminal.update(&mut cx, |terminal, cx| terminal.set_waits_to_respawn(false, cx));
        show(QUESTION, &terminal, &mut cx);
        box_has_the_keys(&mut cx, "after the connection was away");

        // Another Mac takes the session and this one takes it back.
        terminal.update(&mut cx, |terminal, cx| {
            terminal.write_output(
                format!("\x1b]0;{}\x07", crate::remote::WATCHING_TITLE).as_bytes(),
                cx,
            )
        });
        show(
            &format!("{QUESTION}Shown in another tab or on another Mac. Press Enter to show it here."),
            &terminal,
            &mut cx,
        );
        input.read_with(&cx, |input, _| assert_eq!(input.screen, Screen::Other));
        terminal.update(&mut cx, |terminal, cx| {
            terminal.write_output(b"\x1b]0;claude\x07", cx)
        });
        show(QUESTION, &terminal, &mut cx);
        box_has_the_keys(&mut cx, "after the tab watched");

        // The next question, after Claude's input row, takes the keys.
        show(&idle, &terminal, &mut cx);
        cx.executor().advance_clock(TYPING_PAUSE);
        terminal.update(&mut cx, |terminal, cx| terminal.set_waits_to_respawn(true, cx));
        cx.run_until_parked();
        terminal.update(&mut cx, |terminal, cx| terminal.set_waits_to_respawn(false, cx));
        show(QUESTION, &terminal, &mut cx);
        cx.executor()
            .advance_clock(SIZE_CLAIM_DELAY + SIZE_CLAIM_HOLD);
        cx.run_until_parked();
        cx.update(|window, cx| assert!(view.read(cx).terminal_is_focused(window)));
    }

    /// The mark the box leaves when it gives the session this terminal's
    /// size (`focus_after_claim`) is used up by the question Claude draws
    /// next. From 2026-11-19 a question the tab reads first took the keys by
    /// its own rule and left the mark, and the next screen that wasn't
    /// Claude's input row, as the note of a tab that watches, moved the keys
    /// out of a box you had gone back to.
    #[gpui::test]
    async fn the_mark_of_a_claimed_size_is_used_once(cx: &mut TestAppContext) {
        let (input, terminal, view, mut cx) = open_box(cx).await;
        show(
            &prompt("⏵⏵ bypass permissions on (shift+tab to cycle) · ← for agents"),
            &terminal,
            &mut cx,
        );
        cx.executor().advance_clock(TYPING_PAUSE);
        // Another terminal's larger screen, which the box can't read, and
        // the box gives the session this terminal's size.
        cx.deactivate_window();
        cx.run_until_parked();
        show("● Working on it\n  more rows of another size", &terminal, &mut cx);
        input.update(&mut cx, |input, _| {
            assert_eq!(input.screen, Screen::Other);
            input.focus_after_claim = true;
        });
        cx.update(|window, _| window.activate_window());
        cx.run_until_parked();
        // Claude draws its question for this size, which takes the keys.
        show(QUESTION, &terminal, &mut cx);
        cx.executor()
            .advance_clock(SIZE_CLAIM_DELAY + SIZE_CLAIM_HOLD);
        cx.run_until_parked();
        cx.update(|window, cx| {
            assert!(view.read(cx).terminal_is_focused(window));
            assert!(!input.read(cx).focus_after_claim);
        });
        // You go back to the box, and another Mac takes the session.
        cx.update(|window, cx| {
            input.read(cx).message_editor.focus_handle(cx).focus(window, cx)
        });
        cx.executor().advance_clock(TYPING_PAUSE);
        terminal.update(&mut cx, |terminal, cx| {
            terminal.write_output(
                format!("\x1b]0;{}\x07", crate::remote::WATCHING_TITLE).as_bytes(),
                cx,
            )
        });
        show(
            &format!("{QUESTION}Shown in another tab or on another Mac. Press Enter to show it here."),
            &terminal,
            &mut cx,
        );
        cx.executor()
            .advance_clock(SIZE_CLAIM_DELAY + SIZE_CLAIM_HOLD);
        cx.run_until_parked();
        cx.update(|window, cx| {
            assert_eq!(input.read(cx).screen, Screen::Other);
            assert!(
                input.read(cx).message_editor.focus_handle(cx).is_focused(window),
                "the box keeps the keys"
            );
        });
    }

    /// The box looks at a screen that isn't Claude's input row a second
    /// after the terminal got its size, also when it got the size without
    /// its screen changing, as a tab does that you switch to.
    #[gpui::test]
    async fn the_wait_after_a_new_size_counts_from_when_the_box_sees_it(
        cx: &mut TestAppContext,
    ) {
        let (input, terminal, _view, mut cx) = open_box(cx).await;
        show(
            &prompt("⏵⏵ bypass permissions on (shift+tab to cycle)"),
            &terminal,
            &mut cx,
        );
        cx.executor().advance_clock(Duration::from_secs(30));
        cx.run_until_parked();
        let before = input.read_with(&cx, |input, _| input.last_size).unwrap();
        cx.simulate_resize(gpui::size(px(700.), px(500.)));
        cx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        let now = cx.executor().now();
        let size = input.read_with(&cx, |input, cx| input.terminal_size(cx));
        assert_ne!(size, before.0, "the terminal has another size");
        input.update_in(&mut cx, |input, window, cx| {
            input.last_size = Some(before);
            input.screen_left_prompt(window, cx);
            assert_eq!(input.last_size, Some((size, now)));
        });
    }

    /// A command you send from the box that opens a picker of Claude's, as
    /// /model, gives the picker the keys at once: what you press next is for
    /// it (before 2026-11-13 the keys stayed in the box, as you had typed in
    /// the last second, and Up and Down went through the box's history).
    #[gpui::test]
    async fn a_commands_picker_takes_the_keys_at_once(cx: &mut TestAppContext) {
        let (input, terminal, view, mut cx) = open_box(cx).await;
        let idle = prompt("⏵⏵ bypass permissions on (shift+tab to cycle) · ← for agents");
        show(&idle, &terminal, &mut cx);
        cx.simulate_input("/model");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        cx.executor().advance_clock(MENU_KEY_GAP * 2);
        cx.run_until_parked();
        assert_eq!(sent(&terminal, &mut cx), ["/model", "\x1b", "\r"]);
        // As Claude Code 2.1.323 draws it.
        show(
            "   Select model\n   Switch between Claude models. Your pick becomes the default for new sessions.\n\n     1. Default     Use the default model (currently Opus 5.5)\n   ❯ 2. Opus 5.5 ✔  Custom Opus model\n     3. Haiku 5.5   Custom Haiku model\n\n   ◉ xHigh effort ←/→ to adjust\n\n   Enter to set as default · s to use this session only · Esc to cancel\n",
            &terminal,
            &mut cx,
        );
        cx.executor().advance_clock(SIZE_CLAIM_DELAY);
        cx.run_until_parked();
        cx.update(|window, cx| {
            assert!(
                view.read(cx).terminal_is_focused(window),
                "the picker has the keys"
            );
        });
        // The pick brings Claude's input row back, and the keys with it.
        show(&idle, &terminal, &mut cx);
        cx.update(|window, cx| {
            assert!(
                input
                    .read(cx)
                    .message_editor
                    .focus_handle(cx)
                    .is_focused(window)
            );
        });
    }

    /// What a command sent from the box leads to takes the keys at once
    /// also when the box can't read it as a panel, in a background
    /// session, where such a screen otherwise waits until the host may be
    /// asked for the session's size: /status of Claude Code 2.1.330 in a
    /// tab of about 50 columns is taller than the screen, its hint out of
    /// view, and kept the keys in the box (the sweep of 2026-11-21).
    #[gpui::test]
    async fn a_commands_panel_the_box_cant_read_takes_the_keys_at_once(cx: &mut TestAppContext) {
        let (input, terminal, view, mut cx) = open_tab_with(
            |context| context.session_id = Rc::new(|_| Some("session".to_string())),
            cx,
        )
        .await;
        let store = cx.update(|_, cx| ClaudeSessionStore::global(cx));
        let live = claude_sessions::LiveSession {
            pid: 1,
            status: LiveStatus::Idle,
            status_since: None,
            cwd: PathBuf::from("/work"),
            started_at: None,
            host: Some("host".into()),
            background: true,
            name: None,
            running_command: false,
            job_id: "2f84d5e1".into(),
            tmux: None,
            version: None,
            job: None,
            wakeup_at: None,
            agent: claude_sessions::Agent::Claude,
            plain: false,
            name_derived: false,
            reported: None,
        };
        let owner = view.entity_id();
        store.update(&mut cx, |store, cx| {
            store.set_remote_sessions(
                owner,
                ("host".to_string(), PathBuf::from("/work")),
                Vec::new(),
                &HashMap::default(),
                cx,
            );
            store.set_host_running(
                "host",
                HashMap::from_iter([("session".to_string(), live)]),
                Instant::now(),
                cx,
            );
        });
        cx.run_until_parked();
        input.read_with(&cx, |input, cx| assert!(input.background_pid(cx).is_some()));
        let idle = prompt("⏵⏵ bypass permissions on (shift+tab to cycle) · ← for agents");
        show(&idle, &terminal, &mut cx);
        // The terminal has had its size for a while.
        cx.executor().advance_clock(SIZE_CLAIM_DELAY * 2);
        cx.run_until_parked();
        cx.simulate_input("/status");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        cx.executor().advance_clock(MENU_KEY_GAP * 2);
        cx.run_until_parked();
        assert_eq!(sent(&terminal, &mut cx), ["/status", "\x1b", "\r"]);
        // Claude draws the panel, whose last rows, with the hint, are
        // below the screen, within the second after your Enter.
        show(
            "  Status   Config   Usage\n\n  Version: 2.1.330\n  Session ID: 2f84d5e1\n  cwd: /work\n  Features: some aren't available while\n  com/docs/en/env-vars ↓\n",
            &terminal,
            &mut cx,
        );
        input.read_with(&cx, |input, _| assert_eq!(input.screen, Screen::Other));
        cx.update(|window, cx| {
            assert!(
                view.read(cx).terminal_is_focused(window),
                "the panel has the keys"
            );
        });
    }

    /// What a command leads to that waited in the box until Claude was
    /// done comes by itself, seconds after your Enter: it settles as any
    /// screen does, and the message begun as it takes the keys goes into
    /// the box. Until 2026-11-21 it counted as opened by you: /memory sent
    /// while Claude worked opened its panel 6 s later, and a sentence
    /// begun 0.4 s after the panel showed vanished into it (the third
    /// review of that day).
    #[gpui::test]
    async fn what_a_command_that_waited_leads_to_is_guarded(cx: &mut TestAppContext) {
        let (input, terminal, view, mut cx) = open_box(cx).await;
        let working = format!(
            "✻ Flowing… (12s)\n{}",
            prompt("⏵⏵ bypass permissions on · esc to interrupt")
        );
        show(&working, &terminal, &mut cx);
        cx.simulate_input("/memory");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        cx.executor().advance_clock(Duration::from_secs(6));
        cx.run_until_parked();
        assert!(sent(&terminal, &mut cx).is_empty(), "the command waits");
        // Claude is done: the command goes, and its panel comes.
        let idle = prompt("⏵⏵ bypass permissions on (shift+tab to cycle)");
        show(&idle, &terminal, &mut cx);
        let mut went = Vec::new();
        for _ in 0..30 {
            cx.executor().advance_clock(Duration::from_millis(100));
            cx.run_until_parked();
            went.extend(sent(&terminal, &mut cx));
            if went.last().is_some_and(|key| key == "\r") {
                break;
            }
        }
        assert_eq!(went, ["/memory", "\x1b", "\r"]);
        // The panel comes right after the command's Enter.
        show(
            "  Memory\n\n  Auto-memory: on\n\n❯ 1. User memory\n  2. Project memory\n\n  Enter to confirm · Esc to cancel\n",
            &terminal,
            &mut cx,
        );
        cx.executor().advance_clock(SIZE_CLAIM_DELAY);
        cx.run_until_parked();
        cx.update(|window, cx| assert!(view.read(cx).terminal_is_focused(window)));
        input.update(&mut cx, |input, cx| {
            assert!(input.handed_at.is_some(), "the panel is guarded");
            input.handed_at = Some(cx.background_executor().now());
        });
        sent(&terminal, &mut cx);
        cx.simulate_input("2 things to fix");
        cx.run_until_parked();
        assert!(sent(&terminal, &mut cx).is_empty(), "the panel got none of it");
        input.read_with(&cx, |input, cx| {
            assert_eq!(input.message_editor.read(cx).text(cx), "2 things to fix")
        });
    }

    /// The panel a command sent from the box opens shows whole as it
    /// comes: the rows the box hid for Claude's input row show in the same
    /// moment (before 2026-11-19 they stayed hidden for 0.3 s, with the
    /// panel's hint, and the panel then moved up).
    #[gpui::test]
    async fn a_commands_panel_shows_whole_at_once(cx: &mut TestAppContext) {
        let (input, terminal, view, mut cx) = open_box(cx).await;
        let idle = prompt("⏵⏵ bypass permissions on (shift+tab to cycle) · ← for agents");
        show(&idle, &terminal, &mut cx);
        view.read_with(&cx, |view, _| assert!(view.bottom_clip().hidden_rows > 0));
        cx.simulate_input("/help");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        cx.executor().advance_clock(MENU_KEY_GAP * 2);
        cx.run_until_parked();
        assert_eq!(sent(&terminal, &mut cx), ["/help", "\x1b", "\r"]);
        // As Claude Code 2.1.327 draws it; no time passes.
        let panel = "  Help  General   Commands   Custom commands\n\n  For more help: https://code.claude.com/docs/en/overview\n\n  ←/→ to switch · Esc to close";
        terminal.update(&mut cx, |terminal, cx| {
            terminal.write_output(b"\x1b[2J\x1b[H", cx);
            terminal.write_output("\n".repeat(60).as_bytes(), cx);
            terminal.write_output(panel.as_bytes(), cx);
        });
        cx.run_until_parked();
        input.read_with(&cx, |input, _| assert_eq!(input.screen, Screen::Question));
        view.read_with(&cx, |view, _| assert_eq!(view.bottom_clip().hidden_rows, 0));

        // A question that comes by itself still settles first: Claude draws
        // its screens in steps.
        show(&idle, &terminal, &mut cx);
        cx.executor().advance_clock(COMMAND_ANSWER);
        terminal.update(&mut cx, |terminal, cx| {
            terminal.write_output(b"\x1b[2J\x1b[H", cx);
            terminal.write_output("\n".repeat(60).as_bytes(), cx);
            terminal.write_output(QUESTION.trim_end().as_bytes(), cx);
        });
        cx.run_until_parked();
        input.read_with(&cx, |input, _| {
            assert!(matches!(input.screen, Screen::Prompt { .. }))
        });
        cx.executor().advance_clock(SCREEN_SETTLE);
        cx.run_until_parked();
        input.read_with(&cx, |input, _| assert_eq!(input.screen, Screen::Question));
    }

    /// The folder trust check of a new folder never takes the keys by
    /// itself: its default answer, "No, exit", ends Claude, and the keys
    /// you go on typing for the new tab would answer it. Messages typed
    /// ahead wait in the order sent and go once the check is answered;
    /// the box's Escape doesn't reach the check. For a few hours on
    /// 2026-11-21 the check took the keys a second after the first
    /// message left the box empty, and the Enter of the second message
    /// picked "No, exit": Claude never started and the message was lost
    /// (the review of that day; this test then asserted that the check
    /// has the keys).
    #[gpui::test]
    async fn the_trust_check_at_start_never_takes_the_keys_by_itself(cx: &mut TestAppContext) {
        let (input, terminal, view, mut cx) = open_box(cx).await;
        let trust = "Quick safety check: Is this a project you\ncreated or one you trust?\n\n❯ No, exit\n  Yes, I trust this folder\n\nEnter to confirm · Esc to cancel\n";
        show(trust, &terminal, &mut cx);
        cx.executor().advance_clock(TYPING_PAUSE * 2);
        cx.run_until_parked();
        let keys_in_the_box = |cx: &mut VisualTestContext| {
            cx.update(|window, cx| {
                !view.read(cx).terminal_is_focused(window)
                    && input
                        .read(cx)
                        .message_editor
                        .focus_handle(cx)
                        .is_focused(window)
            })
        };
        assert!(keys_in_the_box(&mut cx));
        sent(&terminal, &mut cx);
        cx.simulate_keystrokes("escape");
        assert!(sent(&terminal, &mut cx).is_empty());

        // Two messages typed ahead, seconds apart: both wait, and the
        // second one's keys stay in the box.
        cx.simulate_input("hello");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        cx.executor().advance_clock(READY_TIMEOUT * 2);
        cx.run_until_parked();
        assert!(keys_in_the_box(&mut cx));
        cx.simulate_input("second");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert!(sent(&terminal, &mut cx).is_empty());
        input.read_with(&cx, |input, _| assert_eq!(queued_texts(input), ["second"]));
        // While they wait, an arrow or Enter in the empty box hands
        // nothing over.
        cx.simulate_keystrokes("down enter");
        cx.run_until_parked();
        assert!(keys_in_the_box(&mut cx));
        assert!(sent(&terminal, &mut cx).is_empty());

        // The check answered, both go, in order.
        show(
            &prompt("⏵⏵ bypass permissions on (shift+tab to cycle) · ← for agents"),
            &terminal,
            &mut cx,
        );
        pass_time(&terminal, &mut cx);
        let sent = sent(&terminal, &mut cx);
        assert!(
            went_in_order(&sent, &["hello", "second"]),
            "both messages go after the check, in order: {sent:?}"
        );
    }

    /// With the keys in the box at a question, an arrow or Enter in the
    /// empty box hands them to the question: Down goes on to it, Enter
    /// doesn't, so the Enter that hands over confirms nothing. So at the
    /// folder trust check. Until 2026-11-21 Down did nothing there and
    /// the Enter went to Claude, which confirmed the answer under the
    /// cursor: "1. Yes" of a permission question where "2." was meant,
    /// and "No, exit" of the trust check (the sweep of that day).
    #[gpui::test]
    async fn an_arrow_or_enter_in_the_empty_box_hands_the_keys_to_the_question(
        cx: &mut TestAppContext,
    ) {
        let (input, terminal, view, mut cx) = open_box(cx).await;
        let idle = prompt("⏵⏵ bypass permissions on (shift+tab to cycle) · ← for agents");
        let to_box = |cx: &mut VisualTestContext| {
            cx.update(|window, cx| {
                input.read(cx).message_editor.focus_handle(cx).focus(window, cx)
            });
            cx.run_until_parked();
        };
        let at_question = |cx: &mut VisualTestContext| {
            cx.update(|window, cx| view.read(cx).terminal_is_focused(window))
        };
        show(&idle, &terminal, &mut cx);
        cx.simulate_input("draft");
        show(QUESTION, &terminal, &mut cx);
        for _ in 0..5 {
            cx.simulate_keystrokes("backspace");
        }
        cx.run_until_parked();
        sent(&terminal, &mut cx);
        assert!(!at_question(&mut cx));
        cx.simulate_keystrokes("down");
        cx.run_until_parked();
        assert!(at_question(&mut cx), "Down hands the keys over");
        assert_eq!(sent(&terminal, &mut cx), ["\x1b[B"], "and goes on to the question");
        cx.update(|window, cx| {
            assert_eq!(
                input.read(cx).note_text(window, cx).as_deref(),
                Some("Answering in the terminal")
            );
        });

        // Back in the box, as with Ctrl+G: Enter hands over and goes no
        // further.
        to_box(&mut cx);
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert!(at_question(&mut cx), "Enter hands the keys over");
        assert!(sent(&terminal, &mut cx).is_empty(), "and confirms nothing");
        to_box(&mut cx);
        cx.simulate_keystrokes("up");
        cx.run_until_parked();
        assert!(at_question(&mut cx));
        assert_eq!(sent(&terminal, &mut cx), ["\x1b[A"]);
        // The answer brings Claude's input row back, and the keys with it.
        show(&idle, &terminal, &mut cx);
        assert!(!at_question(&mut cx));

    }

    /// The Enter that hands the keys to the folder trust check doesn't
    /// confirm "No, exit", the answer its cursor starts on.
    #[gpui::test]
    async fn enter_in_the_empty_box_hands_the_keys_to_the_trust_check(cx: &mut TestAppContext) {
        let (_input, terminal, view, mut cx) = open_box(cx).await;
        let trust = "Quick safety check: Is this a project you\ncreated or one you trust?\n\n❯ No, exit\n  Yes, I trust this folder\n\nEnter to confirm · Esc to cancel\n";
        show(trust, &terminal, &mut cx);
        sent(&terminal, &mut cx);
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        cx.update(|window, cx| assert!(view.read(cx).terminal_is_focused(window)));
        assert!(sent(&terminal, &mut cx).is_empty(), "\"No, exit\" isn't confirmed");
    }

    /// While a message waits behind the folder trust check, or another
    /// question, an arrow or Enter in the empty box hands nothing over,
    /// and the bottom row tells how to answer. Until 2026-11-21 Enter did
    /// nothing there and Down said "Claude doesn't run in this tab yet"
    /// (the second review of that day).
    #[gpui::test]
    async fn the_box_tells_how_to_answer_while_a_message_waits_behind_a_question(
        cx: &mut TestAppContext,
    ) {
        let (input, terminal, view, mut cx) = open_box(cx).await;
        let trust = "Quick safety check: Is this a project you\ncreated or one you trust?\n\n❯ No, exit\n  Yes, I trust this folder\n\nEnter to confirm · Esc to cancel\n";
        show(trust, &terminal, &mut cx);
        cx.simulate_input("hello");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        cx.executor().advance_clock(TYPING_PAUSE * 2);
        cx.run_until_parked();
        sent(&terminal, &mut cx);
        for key in ["down", "enter", "up"] {
            input.update(&mut cx, |input, _| input.flash = None);
            cx.simulate_keystrokes(key);
            cx.run_until_parked();
            input.read_with(&cx, |input, _| {
                assert_eq!(
                    input.flash.as_deref(),
                    Some("Your message goes after Claude's question: Ctrl+G to answer it"),
                    "after {key}"
                );
            });
        }
        cx.update(|window, cx| assert!(!view.read(cx).terminal_is_focused(window)));
        assert!(sent(&terminal, &mut cx).is_empty());
        input.read_with(&cx, |input, cx| {
            assert!(input.sending.is_some());
            assert!(input.message_editor.read(cx).is_empty(cx));
        });
    }

    /// A message begun in the moment after a question took the keys by
    /// itself goes into the box and brings the keys back with it; the
    /// question stays as it is. You may not have read it yet, as with a
    /// dialog that opens under your hands. Once that moment is over, what
    /// you type is the question's, digits too, as in Claude Code. Until
    /// 2026-11-21 the keys were the question's at once: a message begun
    /// 0.5 s or 1 s after a permission question showed lost its "2" to
    /// "2. Yes, and always allow access to …" (the second review of that
    /// day).
    #[gpui::test]
    async fn what_you_type_as_a_question_takes_the_keys_goes_into_the_box(
        cx: &mut TestAppContext,
    ) {
        let (input, terminal, view, mut cx) = open_box(cx).await;
        let idle = prompt("⏵⏵ bypass permissions on (shift+tab to cycle) · ← for agents");
        show(&idle, &terminal, &mut cx);
        cx.executor().advance_clock(TYPING_PAUSE);
        show(QUESTION, &terminal, &mut cx);
        cx.executor().advance_clock(SIZE_CLAIM_DELAY);
        cx.run_until_parked();
        cx.update(|window, cx| assert!(view.read(cx).terminal_is_focused(window)));
        sent(&terminal, &mut cx);
        cx.simulate_input("2 things to fix");
        cx.run_until_parked();
        assert!(sent(&terminal, &mut cx).is_empty(), "the question got none of it");
        cx.update(|window, cx| {
            assert_eq!(input.read(cx).message_editor.read(cx).text(cx), "2 things to fix");
            assert!(!view.read(cx).terminal_is_focused(window), "the keys are back in the box");
            assert_eq!(
                input.read(cx).note_text(window, cx).as_deref(),
                Some("Claude is asking above")
            );
        });

        // The box empty again, Down hands the keys over; once the moment
        // is over, a digit picks an answer.
        for _ in 0..15 {
            cx.simulate_keystrokes("backspace");
        }
        cx.simulate_keystrokes("down");
        cx.run_until_parked();
        cx.update(|window, cx| assert!(view.read(cx).terminal_is_focused(window)));
        cx.executor().advance_clock(QUESTION_GUARD);
        cx.run_until_parked();
        sent(&terminal, &mut cx);
        cx.simulate_input("2");
        cx.run_until_parked();
        assert_eq!(sent(&terminal, &mut cx), ["2"]);
        input.read_with(&cx, |input, cx| assert!(input.message_editor.read(cx).is_empty(cx)));
    }

    /// Two Enters in the empty box, as fast as a double tap: the first
    /// hands the keys to the question, the second goes nowhere and the
    /// bottom row says that Enter again answers. Half a second later
    /// Enter answers. Until 2026-11-21 the second Enter, 120 ms after the
    /// first, confirmed "1. Yes" (the second review of that day).
    #[gpui::test]
    async fn the_enter_after_the_one_that_hands_the_keys_over_confirms_nothing(
        cx: &mut TestAppContext,
    ) {
        let (input, terminal, view, mut cx) = open_box(cx).await;
        let idle = prompt("⏵⏵ bypass permissions on (shift+tab to cycle) · ← for agents");
        show(&idle, &terminal, &mut cx);
        cx.simulate_input("draft");
        show(QUESTION, &terminal, &mut cx);
        for _ in 0..5 {
            cx.simulate_keystrokes("backspace");
        }
        cx.run_until_parked();
        sent(&terminal, &mut cx);
        cx.simulate_keystrokes("enter enter");
        cx.run_until_parked();
        cx.update(|window, cx| assert!(view.read(cx).terminal_is_focused(window)));
        assert!(sent(&terminal, &mut cx).is_empty(), "nothing is confirmed");
        input.read_with(&cx, |input, _| {
            assert_eq!(
                input.flash.as_deref(),
                Some("Claude asks above: Enter again answers it")
            );
        });
        cx.executor().advance_clock(ENTER_GUARD);
        cx.run_until_parked();
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert_eq!(sent(&terminal, &mut cx), ["\r"]);
    }

    /// Down and Enter, as fast as you press them after reading the
    /// question, answer it: once a Down went to the question since the
    /// keys moved, the Enter after it goes at once, whether the Down
    /// handed the keys over from the empty box or was typed at a question
    /// that had taken them by itself. With the half second for every
    /// Enter, Down and Enter 0.2 s apart left the Enter unsent (the third
    /// review of 2026-11-21). After Up the half second stays: it is the
    /// box's key for the last message, and at a question its cursor wraps
    /// to the last answer, at the folder trust check "Yes, I trust this
    /// folder".
    #[gpui::test]
    async fn enter_right_after_a_down_answers_the_question(cx: &mut TestAppContext) {
        let (input, terminal, view, mut cx) = open_box(cx).await;
        let idle = prompt("⏵⏵ bypass permissions on (shift+tab to cycle) · ← for agents");
        show(&idle, &terminal, &mut cx);
        // The keys in the box, the draft deleted: Down hands them over.
        cx.simulate_input("draft");
        show(QUESTION, &terminal, &mut cx);
        for _ in 0..5 {
            cx.simulate_keystrokes("backspace");
        }
        cx.run_until_parked();
        sent(&terminal, &mut cx);
        cx.simulate_keystrokes("down enter");
        cx.run_until_parked();
        assert_eq!(sent(&terminal, &mut cx), ["\x1b[B", "\r"]);

        // A question that took the keys by itself, a moment ago.
        show(&idle, &terminal, &mut cx);
        cx.executor().advance_clock(TYPING_PAUSE);
        show(QUESTION, &terminal, &mut cx);
        cx.executor().advance_clock(SIZE_CLAIM_DELAY);
        cx.run_until_parked();
        cx.update(|window, cx| assert!(view.read(cx).terminal_is_focused(window)));
        input.update(&mut cx, |input, cx| {
            input.handed_at = Some(cx.background_executor().now());
        });
        sent(&terminal, &mut cx);
        cx.simulate_keystrokes("down enter");
        cx.run_until_parked();
        assert_eq!(sent(&terminal, &mut cx), ["\x1b[B", "\r"]);

        // Up, then Enter: the Enter goes nowhere for half a second.
        show(&idle, &terminal, &mut cx);
        cx.executor().advance_clock(TYPING_PAUSE);
        show(QUESTION, &terminal, &mut cx);
        cx.executor().advance_clock(SIZE_CLAIM_DELAY);
        cx.run_until_parked();
        input.update(&mut cx, |input, cx| {
            input.handed_at = Some(cx.background_executor().now());
        });
        sent(&terminal, &mut cx);
        cx.simulate_keystrokes("up enter");
        cx.run_until_parked();
        assert_eq!(sent(&terminal, &mut cx), ["\x1b[A"], "the last answer isn't confirmed");
        // What you type keeps going to the box, whatever arrows went.
        cx.simulate_keystrokes("down");
        cx.simulate_input("1 more thing");
        cx.run_until_parked();
        assert_eq!(sent(&terminal, &mut cx), ["\x1b[B"]);
        input.read_with(&cx, |input, cx| {
            assert_eq!(input.message_editor.read(cx).text(cx), "1 more thing")
        });
    }

    /// The same at the folder trust check, whose cursor starts on "No,
    /// exit": two Enters 120 ms apart ended Claude before it started.
    #[gpui::test]
    async fn two_quick_enters_at_the_trust_check_confirm_nothing(cx: &mut TestAppContext) {
        let (_input, terminal, view, mut cx) = open_box(cx).await;
        let trust = "Quick safety check: Is this a project you\ncreated or one you trust?\n\n❯ No, exit\n  Yes, I trust this folder\n\nEnter to confirm · Esc to cancel\n";
        show(trust, &terminal, &mut cx);
        sent(&terminal, &mut cx);
        cx.simulate_keystrokes("enter enter");
        cx.run_until_parked();
        cx.update(|window, cx| assert!(view.read(cx).terminal_is_focused(window)));
        let sent = sent(&terminal, &mut cx);
        assert!(sent.is_empty(), "\"No, exit\" isn't confirmed: {sent:?}");
    }

    /// Up in the empty box, pressed for the last message, hands the keys
    /// to the question; arrows typed next go on to it, and the message
    /// typed after that goes into the box, its first digit too. Until
    /// 2026-11-21 the "1" of "1 more thing" picked "1. Yes" (the second
    /// review of that day).
    #[gpui::test]
    async fn an_arrow_that_hands_the_keys_over_leaves_what_you_type_next_to_the_box(
        cx: &mut TestAppContext,
    ) {
        let (input, terminal, view, mut cx) = open_box(cx).await;
        let idle = prompt("⏵⏵ bypass permissions on (shift+tab to cycle) · ← for agents");
        show(&idle, &terminal, &mut cx);
        cx.simulate_input("draft");
        show(QUESTION, &terminal, &mut cx);
        for _ in 0..5 {
            cx.simulate_keystrokes("backspace");
        }
        cx.run_until_parked();
        sent(&terminal, &mut cx);
        cx.simulate_keystrokes("up");
        cx.run_until_parked();
        cx.update(|window, cx| assert!(view.read(cx).terminal_is_focused(window)));
        cx.simulate_keystrokes("down");
        cx.run_until_parked();
        assert_eq!(sent(&terminal, &mut cx), ["\x1b[A", "\x1b[B"], "arrows answer nothing");
        cx.simulate_input("1 more thing");
        cx.run_until_parked();
        assert!(sent(&terminal, &mut cx).is_empty(), "the question got none of it");
        cx.update(|window, cx| {
            assert_eq!(input.read(cx).message_editor.read(cx).text(cx), "1 more thing");
            assert!(!view.read(cx).terminal_is_focused(window));
        });
    }

    /// A question you turned to yourself, as with Ctrl+G or a click on
    /// the terminal, gets every key at once, as in Claude Code.
    #[gpui::test]
    async fn a_question_you_turned_to_gets_what_you_type_at_once(cx: &mut TestAppContext) {
        let (input, terminal, view, mut cx) = open_box(cx).await;
        let idle = prompt("⏵⏵ bypass permissions on (shift+tab to cycle) · ← for agents");
        show(&idle, &terminal, &mut cx);
        cx.simulate_input("draft");
        show(QUESTION, &terminal, &mut cx);
        for _ in 0..5 {
            cx.simulate_keystrokes("backspace");
        }
        cx.update(|window, cx| view.read(cx).terminal_focus_handle().focus(window, cx));
        cx.run_until_parked();
        cx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        sent(&terminal, &mut cx);
        cx.simulate_input("2");
        cx.run_until_parked();
        assert_eq!(sent(&terminal, &mut cx), ["2"]);
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert_eq!(sent(&terminal, &mut cx), ["\r"]);
        input.read_with(&cx, |input, cx| assert!(input.message_editor.read(cx).is_empty(cx)));
    }

    /// A question that came while the box held a draft never takes the
    /// keys later by itself, however long the box is empty: what you type
    /// goes into the box, digits too. For a few hours on 2026-11-21 it
    /// took them a second after the box was empty: with the draft deleted
    /// and 1.4 s of thought, the "2" of "2 things to fix" picked "2. Yes,
    /// and always allow access to …", the command ran and the rule stayed
    /// (the review of that day, Claude Code 2.1.330; this test then
    /// asserted that the question has the keys).
    #[gpui::test]
    async fn a_question_never_takes_the_keys_from_the_box_later(cx: &mut TestAppContext) {
        let (input, terminal, view, mut cx) = open_box(cx).await;
        let idle = prompt("⏵⏵ bypass permissions on (shift+tab to cycle) · ← for agents");
        show(&idle, &terminal, &mut cx);
        cx.simulate_input("draft");
        show(QUESTION, &terminal, &mut cx);
        cx.executor().advance_clock(SIZE_CLAIM_DELAY + TYPING_PAUSE);
        cx.run_until_parked();
        cx.update(|window, cx| {
            assert!(!view.read(cx).terminal_is_focused(window));
            assert_eq!(
                input.read(cx).note_text(window, cx).as_deref(),
                Some("Claude is asking above")
            );
        });
        for _ in 0..5 {
            cx.simulate_keystrokes("backspace");
        }
        cx.run_until_parked();
        sent(&terminal, &mut cx);
        cx.executor().advance_clock(TYPING_PAUSE * 5);
        cx.run_until_parked();
        cx.update(|window, cx| {
            assert!(
                !view.read(cx).terminal_is_focused(window),
                "the keys are still in the box"
            );
        });
        cx.simulate_input("2 things to fix");
        cx.run_until_parked();
        assert!(sent(&terminal, &mut cx).is_empty());
        input.read_with(&cx, |input, cx| {
            assert_eq!(input.message_editor.read(cx).text(cx), "2 things to fix")
        });
        // At Claude's input row the empty box's Enter goes to Claude.
        for _ in 0..15 {
            cx.simulate_keystrokes("backspace");
        }
        show(&idle, &terminal, &mut cx);
        sent(&terminal, &mut cx);
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert_eq!(sent(&terminal, &mut cx), ["\r"]);
    }

    /// A message that waits behind a question keeps the keys in the box,
    /// where the next message starts: its first character must not answer
    /// the question. So does a message that waits as Claude asks. For a
    /// few hours on 2026-11-21 the question took the keys a second after
    /// the message left the box empty, while the bottom row still said
    /// "Answer Ctrl-G", and the "1" starting the next message picked
    /// "1. Yes" (the review of that day).
    #[gpui::test]
    async fn a_message_waiting_behind_a_question_keeps_the_keys_in_the_box(
        cx: &mut TestAppContext,
    ) {
        let (input, terminal, view, mut cx) = open_box(cx).await;
        let idle = prompt("⏵⏵ bypass permissions on (shift+tab to cycle) · ← for agents");
        show(&idle, &terminal, &mut cx);
        cx.simulate_input("say only AFTER1");
        show(QUESTION, &terminal, &mut cx);
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        cx.executor().advance_clock(TYPING_PAUSE * 3);
        cx.run_until_parked();
        sent(&terminal, &mut cx);
        // An arrow hands nothing over while the message waits.
        cx.simulate_keystrokes("down");
        cx.simulate_input("1 more thing");
        cx.run_until_parked();
        cx.update(|window, cx| assert!(!view.read(cx).terminal_is_focused(window)));
        assert!(sent(&terminal, &mut cx).is_empty());
        input.read_with(&cx, |input, cx| {
            assert_eq!(input.message_editor.read(cx).text(cx), "1 more thing")
        });

    }

    /// Claude asks while a message of the box waits for it to be done:
    /// the keys stay in the box, where the next message starts.
    #[gpui::test]
    async fn a_question_leaves_the_keys_in_a_box_whose_message_waits(cx: &mut TestAppContext) {
        let (input, terminal, view, mut cx) = open_box(cx).await;
        let working = format!(
            "✻ Flowing… (12s)\n{}",
            prompt("⏵⏵ bypass permissions on · esc to interrupt")
        );
        show(&working, &terminal, &mut cx);
        cx.simulate_input("/compact");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        cx.executor().advance_clock(TYPING_PAUSE * 2);
        cx.run_until_parked();
        input.read_with(&cx, |input, _| assert!(input.sending.is_some()));
        show(QUESTION, &terminal, &mut cx);
        cx.executor().advance_clock(SIZE_CLAIM_DELAY);
        cx.run_until_parked();
        cx.update(|window, cx| assert!(!view.read(cx).terminal_is_focused(window)));
    }

    /// A question you left for the box yourself, as with Ctrl+G, keeps the
    /// keys there also once the box is empty again, where a digit is text
    /// of the box; the box's Enter then hands the keys to the question
    /// and doesn't answer it.
    #[gpui::test]
    async fn a_question_you_left_for_the_box_stays_left_once_the_box_is_empty(
        cx: &mut TestAppContext,
    ) {
        let (input, terminal, view, mut cx) = open_box(cx).await;
        let idle = prompt("⏵⏵ bypass permissions on (shift+tab to cycle) · ← for agents");
        show(&idle, &terminal, &mut cx);
        cx.executor().advance_clock(TYPING_PAUSE);
        show(QUESTION, &terminal, &mut cx);
        cx.executor().advance_clock(SIZE_CLAIM_DELAY);
        cx.run_until_parked();
        cx.update(|window, cx| {
            assert!(view.read(cx).terminal_is_focused(window));
            input.read(cx).message_editor.focus_handle(cx).focus(window, cx);
        });
        cx.run_until_parked();
        cx.simulate_input("x");
        cx.simulate_keystrokes("backspace");
        cx.executor().advance_clock(TYPING_PAUSE * 3);
        cx.run_until_parked();
        cx.update(|window, cx| {
            assert!(!view.read(cx).terminal_is_focused(window));
        });
        sent(&terminal, &mut cx);
        cx.simulate_input("7");
        cx.simulate_keystrokes("backspace");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert!(sent(&terminal, &mut cx).is_empty());
        cx.update(|window, cx| {
            assert!(
                view.read(cx).terminal_is_focused(window),
                "Enter hands the keys to the question"
            );
        });
    }

    /// A message sent while Claude asks waits for the answer, however long
    /// that takes, and goes once Claude's input row is back. Until
    /// 2026-11-21 the 10 s Claude's input row gets to show counted through
    /// the question: a message that had waited longer came back into the
    /// box with "Claude doesn't show its input row" the moment the question
    /// was answered (twice on a test instance that day, 12 s after the
    /// send).
    #[gpui::test]
    async fn a_message_sent_while_claude_asks_goes_once_the_question_is_answered(
        cx: &mut TestAppContext,
    ) {
        let (input, terminal, _view, mut cx) = open_box(cx).await;
        let idle = prompt("⏵⏵ bypass permissions on (shift+tab to cycle) · ← for agents");
        show(&idle, &terminal, &mut cx);
        cx.simulate_input("say only AQ1");
        show(QUESTION, &terminal, &mut cx);
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        for _ in 0..125 {
            cx.executor().advance_clock(Duration::from_millis(100));
            cx.run_until_parked();
        }
        assert!(sent(&terminal, &mut cx).is_empty());
        cx.update(|window, cx| {
            assert_eq!(
                input.read(cx).note_text(window, cx).as_deref(),
                Some("Sends after Claude's question")
            );
        });
        show(&idle, &terminal, &mut cx);
        cx.executor().advance_clock(Duration::from_millis(200));
        cx.run_until_parked();
        assert_eq!(sent(&terminal, &mut cx), ["say only AQ1 ", "\r"]);
        input.read_with(&cx, |input, cx| {
            assert!(input.message_editor.read(cx).is_empty(cx));
            assert!(input.sending.is_none());
        });
    }

    /// A command Claude Code runs the moment it comes goes while Claude
    /// works, as /model and /cost, another name of /usage (2.1.330). Until
    /// 2026-11-21 the box held every message that starts with "/" until
    /// the turn's end, also a path. A command Claude would keep in its
    /// own queue until the turn's end, as /clear, waits in the box, and a
    /// message sent after it waits behind it: Claude takes a message into
    /// the running turn, and for a few hours on 2026-11-21 one sent after
    /// /clear ended in the conversation /clear then dropped (the review
    /// of that day).
    #[gpui::test]
    async fn a_command_claude_runs_at_once_goes_while_claude_works(cx: &mut TestAppContext) {
        let (input, terminal, _view, mut cx) = open_box(cx).await;
        let working = format!(
            "✻ Flowing… (12s)\n{}",
            prompt("⏵⏵ bypass permissions on · esc to interrupt")
        );
        show(&working, &terminal, &mut cx);
        cx.simulate_input("/home/me/x.log look at this");
        cx.simulate_keystrokes("enter");
        cx.executor().advance_clock(Duration::from_millis(200));
        cx.run_until_parked();
        assert_eq!(sent(&terminal, &mut cx), ["/home/me/x.log look at this", "\r"]);
        for command in ["/model", "/cost"] {
            show(&working, &terminal, &mut cx);
            cx.simulate_input(command);
            cx.simulate_keystrokes("enter");
            cx.executor().advance_clock(Duration::from_secs(1));
            cx.run_until_parked();
            assert_eq!(sent(&terminal, &mut cx), [command, "\r"]);
        }
        show(&working, &terminal, &mut cx);
        cx.simulate_input("/clear");
        cx.simulate_keystrokes("enter");
        cx.executor().advance_clock(Duration::from_secs(1));
        cx.run_until_parked();
        cx.simulate_input("say only after");
        cx.simulate_keystrokes("enter");
        cx.executor().advance_clock(Duration::from_secs(1));
        cx.run_until_parked();
        assert!(sent(&terminal, &mut cx).is_empty());
        cx.update(|window, cx| {
            assert_eq!(
                input.read(cx).note_text(window, cx).as_deref(),
                Some("Sends when Claude is done")
            );
        });
        input.read_with(&cx, |input, _| assert_eq!(queued_texts(input), ["say only after"]));
        // Claude is done: the command goes, and the message after it.
        let idle = prompt("⏵⏵ bypass permissions on (shift+tab to cycle)");
        for _ in 0..40 {
            show(&idle, &terminal, &mut cx);
            cx.executor().advance_clock(Duration::from_millis(100));
            cx.run_until_parked();
        }
        let sent = sent(&terminal, &mut cx);
        assert!(
            went_in_order(&sent, &["/clear", "say only after"]),
            "the command first, then the message: {sent:?}"
        );
        assert_eq!(command_name("/model opus"), Some("model"));
        assert_eq!(command_name("  /co"), Some("co"));
        assert_eq!(command_name("/"), Some(""));
        assert_eq!(command_name("/home/me/x.log look"), None);
        assert_eq!(command_name("no command"), None);
    }

    /// Escape closes what Claude shows above, a question or a panel, also
    /// with text in the box, which stays, as the box's bottom row says
    /// ("Escape to close it"). Until 2026-11-21 only an empty box sent it.
    #[gpui::test]
    async fn escape_with_text_closes_a_question_the_box_settled_on(cx: &mut TestAppContext) {
        let (input, terminal, _view, mut cx) = open_box(cx).await;
        let idle = prompt("⏵⏵ bypass permissions on (shift+tab to cycle) · ← for agents");
        show(&idle, &terminal, &mut cx);
        cx.simulate_input("next one");
        show(QUESTION, &terminal, &mut cx);
        cx.run_until_parked();
        sent(&terminal, &mut cx);
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        assert_eq!(sent(&terminal, &mut cx), ["\x1b"]);
        input.read_with(&cx, |input, cx| {
            assert_eq!(input.message_editor.read(cx).text(cx), "next one")
        });
    }

    /// The second of two quick Escapes, after the first closed a panel or
    /// cancelled a question, goes nowhere: Claude, which works on behind
    /// it, would take it as its stop. On 2026-11-21, with /model's picker
    /// over Claude's work and text in the box, two Escapes 150 ms apart
    /// closed the picker and stopped Claude (the review of that day). Half
    /// a second later Escape stops Claude as ever.
    #[gpui::test]
    async fn an_escape_right_after_one_that_closed_a_panel_stops_nothing(cx: &mut TestAppContext) {
        let (input, terminal, _view, mut cx) = open_box(cx).await;
        let working = format!(
            "✻ Flowing… (12s)\n{}",
            prompt("⏵⏵ bypass permissions on · esc to interrupt")
        );
        show(&working, &terminal, &mut cx);
        cx.simulate_input("next one");
        show(QUESTION, &terminal, &mut cx);
        sent(&terminal, &mut cx);
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        assert_eq!(sent(&terminal, &mut cx), ["\x1b"]);
        // The panel is gone and Claude's input row back, in the same
        // moment.
        terminal.update(&mut cx, |terminal, cx| {
            terminal.write_output(b"\x1b[2J\x1b[H", cx);
            terminal.write_output("\n".repeat(60).as_bytes(), cx);
            terminal.write_output(working.trim_end().as_bytes(), cx);
        });
        cx.run_until_parked();
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        assert!(sent(&terminal, &mut cx).is_empty(), "Claude isn't stopped");
        input.read_with(&cx, |input, cx| {
            assert_eq!(input.message_editor.read(cx).text(cx), "next one")
        });
        cx.executor().advance_clock(CLOSE_SETTLE);
        cx.run_until_parked();
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        assert_eq!(sent(&terminal, &mut cx), ["\x1b"], "this one stops Claude");
    }

    /// A tab that watches a session another tab or Mac shows sends
    /// nothing of the box to what it sees there: an Escape with text in
    /// the box, while Claude works on a question in the other tab, goes
    /// nowhere and the bottom row says why. Until 2026-11-21 it was
    /// written into the terminal (found by reading the code in the review
    /// of that day).
    #[gpui::test]
    async fn escape_in_a_tab_that_watches_goes_to_no_question(cx: &mut TestAppContext) {
        let (input, terminal, view, mut cx) = open_tab_with(
            |context| context.session_id = Rc::new(|_| Some("session".to_string())),
            cx,
        )
        .await;
        let store = cx.update(|_, cx| ClaudeSessionStore::global(cx));
        let live = claude_sessions::LiveSession {
            pid: 1,
            status: LiveStatus::Working,
            status_since: None,
            cwd: PathBuf::from("/work"),
            started_at: None,
            host: Some("host".into()),
            background: false,
            name: None,
            running_command: false,
            job_id: "2f84d5e1".into(),
            tmux: None,
            version: None,
            job: None,
            wakeup_at: None,
            agent: claude_sessions::Agent::Claude,
            plain: false,
            name_derived: false,
            reported: None,
        };
        let owner = view.entity_id();
        store.update(&mut cx, |store, cx| {
            store.set_remote_sessions(
                owner,
                ("host".to_string(), PathBuf::from("/work")),
                Vec::new(),
                &HashMap::default(),
                cx,
            );
            store.set_host_running(
                "host",
                HashMap::from_iter([("session".to_string(), live)]),
                Instant::now(),
                cx,
            );
        });
        cx.run_until_parked();
        show(
            &prompt("⏵⏵ bypass permissions on (shift+tab to cycle)"),
            &terminal,
            &mut cx,
        );
        terminal.update(&mut cx, |terminal, cx| {
            terminal.write_output(
                format!("\x1b]0;{}\x07", crate::remote::WATCHING_TITLE).as_bytes(),
                cx,
            )
        });
        show(
            &format!("{}Shown in another tab or on another Mac. Press Enter to show it here.", QUESTION),
            &terminal,
            &mut cx,
        );
        input.read_with(&cx, |input, cx| assert!(input.watches(cx) && input.working(cx)));
        cx.simulate_input("next one");
        cx.run_until_parked();
        sent(&terminal, &mut cx);
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        assert!(sent(&terminal, &mut cx).is_empty());
        input.read_with(&cx, |input, cx| {
            assert_eq!(input.message_editor.read(cx).text(cx), "next one");
            assert_eq!(
                input.flash.as_deref(),
                Some("Another tab shows this session: Enter shows it here")
            );
        });
    }

    /// Claude's list of sessions in the tab, as after /exit: the Enter of
    /// the empty box goes there, which goes back to the session, as the
    /// bottom row says; its Escape doesn't, as it would close the tab,
    /// and the bottom row says so. For a few hours on 2026-11-21 the
    /// Enter went nowhere, and no key of the box led back to the session,
    /// while its Escape closed the tab (end to end that day).
    #[gpui::test]
    async fn enter_in_the_empty_box_goes_back_from_claudes_list_of_sessions(
        cx: &mut TestAppContext,
    ) {
        let (input, terminal, _view, mut cx) = open_box(cx).await;
        let idle = prompt("⏵⏵ bypass permissions on (shift+tab to cycle)");
        show(&idle, &terminal, &mut cx);
        let list = format!(
            "Background sessions\n  ● say only OK  idle\n{RULE}\n❯ describe a task for a new session\n{RULE}\n  enter to open · ? for shortcuts\n"
        );
        show(&list, &terminal, &mut cx);
        input.read_with(&cx, |input, _| assert!(input.session_list));
        sent(&terminal, &mut cx);
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        assert!(sent(&terminal, &mut cx).is_empty(), "the tab would close");
        input.read_with(&cx, |input, _| {
            assert_eq!(
                input.flash.as_deref(),
                Some("Escape would close this tab: Enter goes back to the session")
            );
        });
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert_eq!(sent(&terminal, &mut cx), ["\r"]);
    }

    #[gpui::test]
    async fn a_taller_box_leaves_the_terminal_size_alone(cx: &mut TestAppContext) {
        let (_input, terminal, _view, mut cx) = open_box(cx).await;
        show(
            &prompt("⏵⏵ bypass permissions on (shift+tab to cycle) · ← for agents"),
            &terminal,
            &mut cx,
        );
        let terminal_lines = |cx: &mut VisualTestContext| {
            cx.update(|window, cx| {
                let _ = window.draw(cx);
                terminal.read(cx).last_content.terminal_bounds.num_lines()
            })
        };
        let before = terminal_lines(&mut cx);
        cx.simulate_input("one");
        for line in ["two", "three", "four"] {
            cx.simulate_keystrokes("shift-enter");
            cx.simulate_input(line);
        }
        cx.run_until_parked();
        assert_eq!(
            terminal_lines(&mut cx),
            before,
            "Claude would draw its screen again"
        );
    }

    /// The messages that wait show above the text, and the box grows over
    /// the terminal for them as it does for more lines of text. Before
    /// 2026-11-18 their rows counted into the height the box keeps in the
    /// layout, so the terminal lost a row or more while a message waited
    /// and got them back when it went, and Claude drew its screen again
    /// both times.
    #[gpui::test]
    async fn waiting_messages_leave_the_terminal_size_alone(cx: &mut TestAppContext) {
        let (input, terminal, view, mut cx) = open_box(cx).await;
        show(
            &prompt("⏵⏵ bypass permissions on · esc to interrupt"),
            &terminal,
            &mut cx,
        );
        let terminal_lines = |cx: &mut VisualTestContext| {
            cx.update(|window, cx| {
                let _ = window.draw(cx);
            });
            cx.run_until_parked();
            cx.update(|window, cx| {
                let _ = window.draw(cx);
                terminal.read(cx).last_content.terminal_bounds.num_lines()
            })
        };
        let before = terminal_lines(&mut cx);
        // A command waits until Claude is done, and the next message behind
        // it: two rows above the text.
        for text in ["/compact", "say only B"] {
            cx.simulate_input(text);
            cx.simulate_keystrokes("enter");
            cx.run_until_parked();
        }
        cx.executor().advance_clock(Duration::from_millis(200));
        cx.run_until_parked();
        input.read_with(&cx, |input, _| {
            assert!(input.sending.is_some() && input.send_note.is_some());
            assert_eq!(queued_texts(input), ["say only B"]);
        });
        assert_eq!(
            terminal_lines(&mut cx),
            before,
            "Claude would draw its screen again"
        );
        let above_text = input.read_with(&cx, |input, _| {
            input.measured_height.get().map(|(_, _, above_text)| above_text)
        });
        assert!(
            above_text.is_some_and(|height| height > px(0.)),
            "the waiting messages show: {above_text:?}"
        );
        assert_eq!(view.read_with(&cx, |view, _| view.raised_rows()), 0);
        // While Claude asks, the rows of its question move up from under
        // the waiting messages.
        show(
            &format!(
                "Which color?\n❯ 1. red\n  2. blue\n{RULE}\n  3. Chat about this\nEnter to select · ↑/↓ to navigate · Esc to cancel\n"
            ),
            &terminal,
            &mut cx,
        );
        assert_eq!(terminal_lines(&mut cx), before, "Claude would draw its screen again");
        assert!(view.read_with(&cx, |view, _| view.raised_rows()) > 0);
        // So do they for a message sent while Claude asks, whose row is
        // measured only once it is drawn.
        input.update_in(&mut cx, |input, window, cx| {
            // Nothing waits any more: the command comes back alone, as
            // a command does, and stays in the box as a draft.
            input.queued.clear();
            input.take_back_waiting(window, cx);
            input.stop_editing_waiting(window, cx);
            let editor = input.message_editor.read(cx).editor().clone();
            editor.update(cx, |editor, cx| editor.set_text("say only E", window, cx));
        });
        let _ = terminal_lines(&mut cx);
        assert_eq!(view.read_with(&cx, |view, _| view.raised_rows()), 0);
        input.update_in(&mut cx, |input, window, cx| input.send(false, window, cx));
        cx.executor().advance_clock(Duration::from_millis(200));
        cx.run_until_parked();
        input.read_with(&cx, |input, cx| {
            assert!(input.sending.is_some() && input.send_note.is_some());
            assert!(input.message_editor.read(cx).is_empty(cx));
        });
        // Without a frame of the test's own: the box draws again by itself
        // once the row is measured.
        assert!(view.read_with(&cx, |view, _| view.raised_rows()) > 0);
        assert_eq!(terminal_lines(&mut cx), before, "Claude would draw its screen again");
        assert!(sent(&terminal, &mut cx).is_empty());
    }

    /// While Claude asks something, a box of several lines keeps them all in
    /// view: it grows over the terminal as it does over Claude's input row,
    /// and the terminal's rows move up by as many rows, so the question and
    /// its answers stay above the box; the terminal keeps its size. Once
    /// Claude's input row is back, the rows are where they were (before
    /// 2026-11-14 the box kept one line while Claude asked).
    #[gpui::test]
    async fn a_box_of_several_lines_keeps_them_while_claude_asks(cx: &mut TestAppContext) {
        let (input, terminal, view, mut cx) = open_box(cx).await;
        let idle = prompt("⏵⏵ bypass permissions on (shift+tab to cycle) · ← for agents");
        show(&idle, &terminal, &mut cx);
        let terminal_lines = |cx: &mut VisualTestContext| {
            cx.update(|window, cx| {
                let _ = window.draw(cx);
                terminal.read(cx).last_content.terminal_bounds.num_lines()
            })
        };
        let before = terminal_lines(&mut cx);
        cx.simulate_input("one");
        for line in ["two", "three"] {
            cx.simulate_keystrokes("shift-enter");
            cx.simulate_input(line);
        }
        cx.run_until_parked();
        let _ = terminal_lines(&mut cx);
        assert_eq!(view.read_with(&cx, |view, _| view.raised_rows()), 0);
        show(
            &format!(
                "Which color?\n❯ 1. red\n  2. blue\n{RULE}\n  3. Chat about this\nEnter to select · ↑/↓ to navigate · Esc to cancel\n"
            ),
            &terminal,
            &mut cx,
        );
        assert_eq!(terminal_lines(&mut cx), before, "Claude would draw its screen again");
        let (box_lines, raised) = cx.update(|_, cx| {
            let box_lines = input.read(cx).measured_height.get().map(|(_, lines, _)| lines);
            let row = terminal.read(cx).last_content.terminal_bounds.line_height;
            let growth = box_line_height(cx) * 2.;
            (box_lines, (growth / row).ceil() as usize)
        });
        assert_eq!(box_lines, Some(3), "the box shows all its lines");
        assert!(raised > 0);
        assert_eq!(view.read_with(&cx, |view, _| view.raised_rows()), raised);
        show(&idle, &terminal, &mut cx);
        assert_eq!(terminal_lines(&mut cx), before);
        assert_eq!(view.read_with(&cx, |view, _| view.raised_rows()), 0);
    }

    #[gpui::test]
    async fn a_first_message_waits_for_claude_to_start(cx: &mut TestAppContext) {
        let (_input, terminal, _view, mut cx) = open_box(cx).await;
        show("Starting Claude…\n", &terminal, &mut cx);
        cx.simulate_input("first");
        sent(&terminal, &mut cx);
        cx.simulate_keystrokes("enter");
        cx.executor().advance_clock(READY_TIMEOUT * 3);
        cx.run_until_parked();
        assert!(
            sent(&terminal, &mut cx).is_empty(),
            "Claude would drop it while it starts"
        );
        show(
            &prompt("⏵⏵ bypass permissions on (shift+tab to cycle) · ← for agents"),
            &terminal,
            &mut cx,
        );
        cx.executor().advance_clock(Duration::from_millis(200));
        cx.run_until_parked();
        assert_eq!(sent(&terminal, &mut cx), ["first ", "\r"]);
    }

    /// A send that fails is in the usage record with its reason, and so is
    /// what the box's bottom row said. Before 2026-11-18 the record had the
    /// `send-message` and nothing after it.
    #[gpui::test]
    async fn a_send_that_fails_is_in_the_usage_record(cx: &mut TestAppContext) {
        let (input, terminal, _view, mut cx) = open_box(cx).await;
        show(
            &prompt("⏵⏵ bypass permissions on (shift+tab to cycle) · ← for agents"),
            &terminal,
            &mut cx,
        );
        cx.simulate_input("hello");
        // Neither Claude's input row nor a question.
        show("Starting Claude…\n", &terminal, &mut cx);
        usage::take();
        cx.simulate_keystrokes("enter");
        cx.executor().advance_clock(READY_TIMEOUT * 2);
        cx.run_until_parked();
        assert!(sent(&terminal, &mut cx).is_empty());
        input.read_with(&cx, |input, cx| assert_eq!(input.text(cx), "hello"));
        let why = "Couldn't send the message: Claude doesn't show its input row";
        let lines = usage::take();
        assert!(
            lines
                .iter()
                .any(|line| line["name"] == "message-back-in-box" && line["why"] == why),
            "{lines:?}"
        );
        assert!(
            lines
                .iter()
                .any(|line| line["name"] == "toast" && line["text"] == why),
            "{lines:?}"
        );
    }

    /// The box of a tab on this machine, whose shell waits for the script
    /// the sidebar types.
    #[cfg(unix)]
    #[gpui::test]
    async fn a_local_tab_keeps_its_rows_until_its_script_ran(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let (first, _, _, mut cx) = open_tab(false, cx).await;
        let (workspace, project) = first.read_with(&cx, |input, _| {
            (input.context.workspace.clone(), input.context.project.clone())
        });
        let builder = cx
            .update(|_, cx| {
                terminal::TerminalBuilder::new(
                    None,
                    terminal::TerminalMode::interactive(),
                    task::Shell::WithArguments {
                        program: "sh".into(),
                        args: Vec::new(),
                        title_override: None,
                    },
                    collections::HashMap::default(),
                    CursorShape::default(),
                    AlternateScroll::On,
                    None,
                    Vec::new(),
                    Duration::ZERO,
                    false,
                    0,
                    cx,
                    Vec::new(),
                    PathStyle::local(),
                )
            })
            .await
            .unwrap();
        let terminal = cx.new(|cx| builder.subscribe(cx));
        for _ in 0..200 {
            if terminal.read_with(&cx, |terminal, _| terminal.pid() == terminal.shell_pid()) {
                break;
            }
            cx.background_executor
                .timer(Duration::from_millis(10))
                .await;
        }
        let rows = BottomClip {
            extra_rows: 6,
            hidden_rows: 0,
        };
        let (view, input) = cx.update(|window, cx| {
            let view = cx.new(|cx| {
                TerminalView::new(
                    terminal.clone(),
                    workspace.clone(),
                    None,
                    project.downgrade(),
                    window,
                    cx,
                )
            });
            view.update(cx, |view, cx| view.set_bottom_clip(rows, cx));
            let input = ClaudeInput::attach(
                InputContext {
                    workspace: workspace.clone(),
                    project: project.clone(),
                    terminal: terminal.clone(),
                    terminal_view: view.downgrade(),
                    store: ClaudeSessionStore::global(cx),
                    host: None,
                    cwd: PathBuf::from(util::path!("/root")),
                    preview: false,
                    session_id: Rc::new(|_| None),
                    agent: Rc::new(|_| claude_sessions::Agent::Claude),
                    reopen: Rc::new(|_, _| {}),
                },
                window,
                cx,
            )
            .unwrap();
            (view, input)
        });
        cx.run_until_parked();
        // Its script said that it starts Claude.
        input.update(&mut cx, |input, _| input.starting = true);
        // The shell is in front, and the script hasn't run.
        assert!(input.read_with(&cx, |input, cx| input.shell_in_front(cx)));
        assert_eq!(
            view.read_with(&cx, |view, _| view.bottom_clip().extra_rows),
            6
        );
        let note = |cx: &mut VisualTestContext| {
            cx.update(|window, cx| input.read(cx).note_text(window, cx))
        };
        assert_eq!(note(&mut cx).as_deref(), Some("Starting Claude…"));

        // Back at the shell after the script, the tab shows all its rows,
        // and a script that was to start Claude didn't.
        input.update_in(&mut cx, |input, window, cx| {
            input.preview_script_seen.set(true);
            input.screen_changed(window, cx);
        });
        assert_eq!(
            view.read_with(&cx, |view, _| view.bottom_clip().extra_rows),
            0
        );
        assert_eq!(note(&mut cx), None);
    }

    /// The box of a Claude tab on this machine, whose program is the attach
    /// script: the tab has no shell to go back to, so the box never takes
    /// its program for one, also while the script itself is in front, as
    /// before `claude attach` runs or under `zed-term`.
    #[cfg(unix)]
    #[gpui::test]
    async fn a_tab_whose_program_is_the_script_has_no_shell(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let (first, _, _, mut cx) = open_tab(false, cx).await;
        let (workspace, project) = first.read_with(&cx, |input, _| {
            (input.context.workspace.clone(), input.context.project.clone())
        });
        let script = task::SpawnInTerminal {
            command: Some("sh".into()),
            ..task::SpawnInTerminal::default()
        };
        let builder = cx
            .update(|_, cx| {
                terminal::TerminalBuilder::new(
                    None,
                    terminal::TerminalMode::task(script),
                    task::Shell::WithArguments {
                        program: "sh".into(),
                        args: Vec::new(),
                        title_override: None,
                    },
                    collections::HashMap::default(),
                    CursorShape::default(),
                    AlternateScroll::On,
                    None,
                    Vec::new(),
                    Duration::ZERO,
                    false,
                    0,
                    cx,
                    Vec::new(),
                    PathStyle::local(),
                )
            })
            .await
            .unwrap();
        let terminal = cx.new(|cx| builder.subscribe(cx));
        for _ in 0..200 {
            if terminal.read_with(&cx, |terminal, _| {
                terminal.pid().is_some() && terminal.pid() == terminal.shell_pid()
            }) {
                break;
            }
            cx.background_executor
                .timer(Duration::from_millis(10))
                .await;
        }
        // The tab's own process is in front, as a shell's would be.
        assert!(terminal.read_with(&cx, |terminal, _| {
            terminal.pid().is_some() && terminal.pid() == terminal.shell_pid()
        }));
        let rows = BottomClip {
            extra_rows: 6,
            hidden_rows: 0,
        };
        let (view, input) = cx.update(|window, cx| {
            let view = cx.new(|cx| {
                TerminalView::new(
                    terminal.clone(),
                    workspace.clone(),
                    None,
                    project.downgrade(),
                    window,
                    cx,
                )
            });
            view.update(cx, |view, cx| view.set_bottom_clip(rows, cx));
            let input = ClaudeInput::attach(
                InputContext {
                    workspace: workspace.clone(),
                    project: project.clone(),
                    terminal: terminal.clone(),
                    terminal_view: view.downgrade(),
                    store: ClaudeSessionStore::global(cx),
                    host: None,
                    cwd: PathBuf::from(util::path!("/root")),
                    preview: false,
                    session_id: Rc::new(|_| None),
                    agent: Rc::new(|_| claude_sessions::Agent::Claude),
                    reopen: Rc::new(|_, _| {}),
                },
                window,
                cx,
            )
            .unwrap();
            (view, input)
        });
        cx.run_until_parked();
        assert!(!input.read_with(&cx, |input, cx| input.shell_in_front(cx)));
        // Also once a program of the tab's ran, the tab keeps the rows of
        // its box.
        input.update_in(&mut cx, |input, window, cx| {
            input.preview_script_seen.set(true);
            input.prompt_shown = true;
            input.screen_changed(window, cx);
        });
        assert!(!input.read_with(&cx, |input, cx| input.back_at_shell(&input.screen, cx)));
        assert_eq!(
            view.read_with(&cx, |view, _| view.bottom_clip().extra_rows),
            6
        );
    }

    #[gpui::test]
    async fn a_preview_gets_its_size_at_once_and_shows_once_drawn(cx: &mut TestAppContext) {
        let (_input, terminal, view, mut cx) = open_tab(true, cx).await;
        // The rows of the preview's input and hint are there before the
        // script draws them, so the terminal doesn't change size for them.
        let columns = terminal.read_with(&cx, |terminal, _| {
            terminal.last_content().terminal_bounds.num_columns()
        });
        let rows = crate::preview::input_rows(columns);
        view.read_with(&cx, |view, _| {
            assert_eq!(
                view.bottom_clip(),
                BottomClip {
                    extra_rows: rows,
                    hidden_rows: rows
                }
            )
        });
        view.update(&mut cx, |view, cx| view.cover_content(cx));
        // The shell's typed command shows no preview yet.
        show(" zsh -f '/tmp/zed-claude-preview/preview.sh'\n", &terminal, &mut cx);
        cx.executor().advance_clock(Duration::from_millis(200));
        cx.run_until_parked();
        assert!(view.read_with(&cx, |view, _| view.content_covered()));
        let hint = "\n  Claude starts when you send a message".repeat(rows - 3);
        show(&format!("● Done.\n{RULE}\n❯ \n{RULE}{hint}\n"), &terminal, &mut cx);
        cx.executor().advance_clock(Duration::from_millis(200));
        cx.run_until_parked();
        view.read_with(&cx, |view, _| {
            assert!(!view.content_covered());
            assert_eq!(view.bottom_clip().extra_rows, rows);
        });
    }

    /// In a tab too narrow for "esc to interrupt" in Claude's footer, the
    /// screen shows nothing of Claude's work while a reply's text comes
    /// in: the host's status decides then, once it is newer than the work
    /// the screen last showed. Before 2026-11-19 such a screen counted as
    /// an idle Claude, in the middle of a turn.
    #[gpui::test]
    async fn a_cut_footer_leaves_it_to_the_host_whether_claude_works(cx: &mut TestAppContext) {
        let (input, terminal, view, mut cx) = open_tab_with(
            |context| context.session_id = Rc::new(|_| Some("session".to_string())),
            cx,
        )
        .await;
        let store = cx.update(|_, cx| ClaudeSessionStore::global(cx));
        let owner = view.entity_id();
        let host_says = |status: LiveStatus, since: u64, cx: &mut VisualTestContext| {
            let live = claude_sessions::LiveSession {
                pid: 1,
                status,
                status_since: Some(SystemTime::UNIX_EPOCH + Duration::from_secs(since)),
                cwd: PathBuf::from("/work"),
                started_at: None,
                host: Some("host".into()),
                // The box asks a real `ps` for the size of a background
                // session's own terminal (`session_size`), which this
                // test reaches after 5 s of the executor's time.
                background: false,
                name: None,
                running_command: false,
                job_id: "2f84d5e1".into(),
                tmux: None,
                version: None,
                job: None,
                wakeup_at: None,
                agent: claude_sessions::Agent::Claude,
                plain: false,
                name_derived: false,
                reported: None,
            };
            store.update(cx, |store, cx| {
                store.set_remote_sessions(
                    owner,
                    ("host".to_string(), PathBuf::from("/work")),
                    Vec::new(),
                    &HashMap::default(),
                    cx,
                );
                store.set_host_running(
                    "host",
                    HashMap::from_iter([("session".to_string(), live)]),
                    Instant::now(),
                    cx,
                );
            });
            cx.run_until_parked();
        };
        let working = |cx: &mut VisualTestContext| input.read_with(cx, |input, cx| input.working(cx));
        // 52 columns, as on the test instance (Claude Code 2.1.322).
        let rule = "─".repeat(52);
        let narrow = |above: &str| {
            format!(
                "{above}\n\n{rule}\n❯\n{rule}\n  ⏵⏵ bypass permissions on (shift+tab to cycle) ·\n"
            )
        };
        host_says(LiveStatus::Idle, 1, &mut cx);
        show(&narrow("● Done."), &terminal, &mut cx);
        assert!(!working(&mut cx));

        // A turn starts, which the host doesn't tell yet.
        show(
            &narrow("● Running 1 shell command…\n\n· Noodling… (0s · ↓ 166 tokens)"),
            &terminal,
            &mut cx,
        );
        assert!(working(&mut cx));
        // The reply's text comes in: no spinner row, and the same footer.
        let streaming =
            narrow("● Step 2: streamed line 0 of the work that Claude\n  does here.");
        show(&streaming, &terminal, &mut cx);
        assert!(working(&mut cx), "the host's idle is from before the turn");
        host_says(LiveStatus::Working, 2, &mut cx);
        assert!(working(&mut cx));
        // The turn ends, which the host tells a moment later.
        show(
            &narrow("● W4\n\n✻ Sautéed for 2s · done 10:57 PM"),
            &terminal,
            &mut cx,
        );
        assert!(working(&mut cx));
        host_says(LiveStatus::Idle, 3, &mut cx);
        assert!(!working(&mut cx));

        // The host tells the end of a turn before the screen's last
        // spinner row comes, as when the terminal's connection is the
        // slower one: that status is not from before the work.
        show(
            &narrow("● Running 1 shell command…\n\n· Noodling… (0s · ↓ 166 tokens)"),
            &terminal,
            &mut cx,
        );
        host_says(LiveStatus::Working, 4, &mut cx);
        host_says(LiveStatus::Idle, 5, &mut cx);
        show(
            &narrow("● Running 1 shell command…\n\n· Noodling… (1s · ↓ 212 tokens)"),
            &terminal,
            &mut cx,
        );
        assert!(working(&mut cx));
        show(
            &narrow("● W5\n\n✻ Sautéed for 1s · done 10:58 PM"),
            &terminal,
            &mut cx,
        );
        assert!(!working(&mut cx));

        // A turn that ends while an agent it started runs in the
        // background: the host says busy until the agent ended, and Claude
        // takes a message at once.
        show(
            &narrow("● Running 1 agent…\n\n· Noodling… (0s · ↓ 166 tokens)"),
            &terminal,
            &mut cx,
        );
        host_says(LiveStatus::Working, 6, &mut cx);
        show(
            &narrow("● launched\n\n✻ Waiting for 1 background agent to finish"),
            &terminal,
            &mut cx,
        );
        assert!(!working(&mut cx));
        // The agent ended, and Claude goes on by itself.
        show(
            &narrow("✻ Waiting for 1 background agent to finish\n\n● The agent is done: streamed line 0 of what it\n  found."),
            &terminal,
            &mut cx,
        );
        assert!(working(&mut cx));
        host_says(LiveStatus::Idle, 7, &mut cx);
        assert!(!working(&mut cx));

        // A footer with room for the hint tells at once.
        host_says(LiveStatus::Working, 8, &mut cx);
        show(
            &prompt("⏵⏵ bypass permissions on (shift+tab to cycle) · ← for agents"),
            &terminal,
            &mut cx,
        );
        assert!(!working(&mut cx));
    }

    #[gpui::test]
    async fn a_preview_becomes_a_claude_tab_once_claude_runs(cx: &mut TestAppContext) {
        let (input, terminal, view, mut cx) = open_tab(true, cx).await;
        // The preview script's own input row, under the box.
        show(
            &format!("● Done.\n{RULE}\n❯ \n{RULE}\n  Claude starts when you send a message\n"),
            &terminal,
            &mut cx,
        );
        input.read_with(&cx, |input, _| assert!(input.context.preview));
        view.read_with(&cx, |view, _| {
            assert_eq!(
                view.bottom_clip(),
                BottomClip {
                    extra_rows: 4,
                    hidden_rows: 4
                }
            )
        });
        cx.simulate_input("hello");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert_eq!(
            sent(&terminal, &mut cx),
            ["hello", "\r"],
            "the preview reads it"
        );
        terminal.update(&mut cx, |terminal, cx| {
            terminal.write_output(format!("\x1b]0;{PREVIEW_SENT_TITLE}\x07").as_bytes(), cx)
        });
        cx.executor().advance_clock(Duration::from_millis(200));
        cx.run_until_parked();

        show(
            &prompt("⏵⏵ bypass permissions on (shift+tab to cycle) · ← for agents"),
            &terminal,
            &mut cx,
        );
        input.read_with(&cx, |input, _| assert!(!input.context.preview));
        view.read_with(&cx, |view, _| assert_eq!(view.bottom_clip().hidden_rows, 4));
    }

    #[gpui::test]
    async fn a_file_dropped_over_selected_text_takes_its_place(cx: &mut TestAppContext) {
        let (input, _terminal, _view, mut cx) = open_box(cx).await;
        input.update(&mut cx, |input, _| input.context.host = Some("devbox".into()));
        let editor = input.read_with(&cx, |input, cx| input.message_editor.read(cx).editor().clone());
        // All of a message that came back is selected; dropping a file of
        // an SSH project put its fold past the end, and Zed panicked.
        cx.simulate_input("hello there");
        cx.update(|window, cx| {
            editor.update(cx, |editor, cx| {
                editor.select_all(&editor::actions::SelectAll, window, cx)
            });
            input.update(cx, |input, cx| {
                input.add_files(vec![PathBuf::from("/tmp/my notes.txt")], window, cx)
            })
        });
        cx.run_until_parked();
        editor.update(&mut cx, |editor, cx| {
            assert_eq!(editor.text(cx), "@\"/tmp/my notes.txt\" ");
            assert!(!editor.display_text(cx).contains("notes"), "{}", editor.display_text(cx));
        });

        // A selection in the middle: the fold covers the mention only.
        cx.update(|window, cx| {
            editor.update(cx, |editor, cx| {
                editor.set_text("keep this end", window, cx);
                editor.change_selections(Default::default(), window, cx, |selections| {
                    selections.select_ranges([MultiBufferOffset(5)..MultiBufferOffset(9)])
                });
            });
            input.update(cx, |input, cx| {
                input.add_files(vec![PathBuf::from("/tmp/a.txt")], window, cx)
            })
        });
        cx.run_until_parked();
        editor.update(&mut cx, |editor, cx| {
            assert_eq!(editor.text(cx), "keep @/tmp/a.txt  end");
            let shown = editor.display_text(cx);
            assert!(shown.starts_with("keep ") && shown.ends_with("  end"), "{shown}");
            assert!(!shown.contains("a.txt"), "{shown}");
        });
    }

    #[gpui::test]
    async fn a_file_whose_mention_went_is_forgotten_next_to_a_longer_one(
        cx: &mut TestAppContext,
    ) {
        let (input, _terminal, _view, mut cx) = open_box(cx).await;
        input.update_in(&mut cx, |input, window, cx| {
            input.local_files = vec![
                LocalFile {
                    path: PathBuf::from("/p/config.yaml"),
                    token: "@/p/config.yaml".into(),
                },
                LocalFile {
                    path: PathBuf::from("/p/config.yaml.bak"),
                    token: "@/p/config.yaml.bak".into(),
                },
            ];
            let editor = input.message_editor.read(cx).editor().clone();
            editor.update(cx, |editor, cx| editor.set_text("compare @/p/config.yaml.bak", window, cx));
        });
        cx.run_until_parked();
        input.update(&mut cx, |input, cx| input.forget_removed_files(cx));
        input.read_with(&cx, |input, _| {
            let kept: Vec<&str> = input.local_files.iter().map(|file| file.token.as_str()).collect();
            assert_eq!(kept, ["@/p/config.yaml.bak"]);
        });
    }

    #[gpui::test]
    async fn a_file_whose_mention_comes_back_with_an_undo_is_sent_again(cx: &mut TestAppContext) {
        let (input, _terminal, _view, mut cx) = open_box(cx).await;
        let editor = input.read_with(&cx, |input, cx| input.message_editor.read(cx).editor().clone());
        input.update_in(&mut cx, |input, window, cx| {
            input.local_files = vec![LocalFile {
                path: PathBuf::from("/Users/me/notes.txt"),
                token: "@/Users/me/notes.txt".into(),
            }];
            editor.update(cx, |editor, cx| editor.set_text("read @/Users/me/notes.txt", window, cx));
        });
        cx.run_until_parked();
        // Cut away, then back, as an undo or a paste of the cut text does.
        for (text, kept) in [("read ", 0), ("read @/Users/me/notes.txt now", 1)] {
            cx.update(|window, cx| editor.update(cx, |editor, cx| editor.set_text(text, window, cx)));
            cx.run_until_parked();
            input.update(&mut cx, |input, cx| input.forget_removed_files(cx));
            input.read_with(&cx, |input, _| assert_eq!(input.local_files.len(), kept, "{text}"));
        }
    }

    #[gpui::test]
    async fn a_file_mentioned_before_chinese_text_stays_in_the_box(cx: &mut TestAppContext) {
        let (input, _terminal, _view, mut cx) = open_box(cx).await;
        input.update_in(&mut cx, |input, window, cx| {
            input.local_files = vec![LocalFile {
                path: PathBuf::from("/Users/me/logs/app.log"),
                token: "@/Users/me/logs/app.log".into(),
            }];
            let editor = input.message_editor.read(cx).editor().clone();
            editor.update(cx, |editor, cx| {
                editor.set_text("@/Users/me/logs/app.log，帮我看看为什么报错", window, cx)
            });
        });
        cx.run_until_parked();
        input.update(&mut cx, |input, cx| input.forget_removed_files(cx));
        input.read_with(&cx, |input, _| {
            let kept: Vec<&str> = input.local_files.iter().map(|file| file.token.as_str()).collect();
            assert_eq!(kept, ["@/Users/me/logs/app.log"]);
        });
    }

    #[gpui::test]
    async fn a_file_dropped_on_the_box_through_the_window_goes_into_it(cx: &mut TestAppContext) {
        let (input, terminal, _view, mut cx) = open_box(cx).await;
        show(
            &prompt("⏵⏵ bypass permissions on (shift+tab to cycle) · ← for agents"),
            &terminal,
            &mut cx,
        );
        let editor = input.read_with(&cx, |input, cx| input.message_editor.read(cx).editor().clone());
        let position = editor
            .read_with(&cx, |editor, _| editor.last_bounds().copied())
            .expect("the box should be drawn")
            .center();
        cx.simulate_event(gpui::FileDropEvent::Entered {
            position,
            paths: gpui::ExternalPaths(vec![PathBuf::from("/tmp/notes.txt")].into()),
        });
        cx.run_until_parked();
        cx.simulate_event(gpui::FileDropEvent::Pending { position });
        cx.run_until_parked();
        cx.simulate_event(gpui::FileDropEvent::Submit { position });
        cx.run_until_parked();
        editor.update(&mut cx, |editor, cx| {
            assert_eq!(editor.text(cx), "@/tmp/notes.txt ");
        });
    }

    /// A bare modal with a spot at the window's top left to drag the
    /// project's files from, as the project panel does.
    struct DragSource {
        selected: workspace::SelectedEntry,
        focus_handle: FocusHandle,
    }

    impl gpui::EventEmitter<gpui::DismissEvent> for DragSource {}

    impl Focusable for DragSource {
        fn focus_handle(&self, _: &App) -> FocusHandle {
            self.focus_handle.clone()
        }
    }

    impl workspace::ModalView for DragSource {
        fn render_bare(&self) -> bool {
            true
        }
    }

    impl Render for DragSource {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div()
                .id("drag-source")
                .absolute()
                .top_0()
                .left_0()
                .size(px(20.))
                .on_drag(
                    workspace::DraggedSelection {
                        active_selection: self.selected,
                        marked_selections: Arc::from([self.selected]),
                    },
                    |_, _, _, cx| cx.new(|_| gpui::Empty),
                )
        }
    }

    /// The box's draft as Claude gets it: its text and the files it mentions.
    fn draft_mentions(input: &Entity<ClaudeInput>, cx: &mut VisualTestContext) -> Vec<String> {
        let blocks = input
            .read_with(cx, |input, cx| input.message_editor.read(cx).draft_contents_now(cx))
            .expect("the mentions should have loaded");
        blocks
            .into_iter()
            .filter_map(|block| match block {
                acp::ContentBlock::ResourceLink(link) => Some(link.uri),
                _ => None,
            })
            .collect()
    }

    #[gpui::test]
    async fn files_dragged_from_the_project_panel_go_into_the_box(cx: &mut TestAppContext) {
        let (input, terminal, view, mut cx) = open_box(cx).await;
        input.update(&mut cx, |input, _| input.context.host = Some("devbox".into()));
        show(
            &prompt("⏵⏵ bypass permissions on (shift+tab to cycle) · ← for agents"),
            &terminal,
            &mut cx,
        );
        let (project, workspace) = input.read_with(&cx, |input, _| {
            (input.context.project.clone(), input.context.workspace.upgrade().unwrap())
        });
        let (selected, project_path) = project.read_with(&cx, |project, cx| {
            let worktree = project.worktrees(cx).next().unwrap().read(cx);
            let entry = worktree.entry_for_path(util::rel_path::rel_path("a.rs")).unwrap();
            (
                workspace::SelectedEntry {
                    worktree_id: worktree.id(),
                    entry_id: entry.id,
                },
                ProjectPath {
                    worktree_id: worktree.id(),
                    path: entry.path.clone(),
                },
            )
        });
        let editor = input.read_with(&cx, |input, cx| input.message_editor.read(cx).editor().clone());
        let on_box = editor
            .read_with(&cx, |editor, _| editor.last_bounds().copied())
            .expect("the box should be drawn")
            .center();
        let on_terminal = gpui::point(on_box.x, on_box.y - px(200.));
        let file_uri = format!("file://{}", util::path!("/root/a.rs"));
        sent(&terminal, &mut cx);
        for position in [on_box, on_terminal] {
            cx.update(|window, cx| {
                editor.update(cx, |editor, cx| editor.set_text("", window, cx));
                workspace.update(cx, |workspace, cx| {
                    workspace.toggle_modal(window, cx, move |_, cx| DragSource {
                        selected,
                        focus_handle: cx.focus_handle(),
                    })
                });
            });
            cx.run_until_parked();
            let start = gpui::point(px(10.), px(10.));
            cx.simulate_mouse_down(start, gpui::MouseButton::Left, gpui::Modifiers::default());
            cx.simulate_mouse_move(
                gpui::point(px(40.), px(40.)),
                gpui::MouseButton::Left,
                gpui::Modifiers::default(),
            );
            cx.run_until_parked();
            for _ in 0..2 {
                cx.simulate_mouse_move(position, gpui::MouseButton::Left, gpui::Modifiers::default());
                cx.run_until_parked();
            }
            cx.simulate_mouse_up(position, gpui::MouseButton::Left, gpui::Modifiers::default());
            cx.run_until_parked();
            // Mentioned as @ picks a file, which Claude reads on the host,
            // and the keys go to the box.
            assert_eq!(draft_mentions(&input, &mut cx), std::slice::from_ref(&file_uri), "{position:?}");
            input.read_with(&cx, |input, _| assert!(input.local_files.is_empty()));
            assert!(sent(&terminal, &mut cx).is_empty(), "{position:?}");
            cx.update(|window, cx| {
                assert!(editor.focus_handle(cx).is_focused(window), "{position:?}");
                workspace.update(cx, |workspace, cx| workspace.hide_modal(window, cx));
            });
        }

        // A file's tab dropped on the terminal too.
        cx.update(|window, cx| editor.update(cx, |editor, cx| editor.set_text("", window, cx)));
        let file_editor = workspace
            .update_in(&mut cx, |workspace, window, cx| {
                workspace.open_path(project_path, None, false, window, cx)
            })
            .await
            .unwrap();
        cx.update(|window, cx| {
            let pane = workspace.read(cx).active_pane().clone();
            let terminal_index = pane.read(cx).index_for_item(&view).unwrap();
            let tab_index = pane.read(cx).index_for_item(&*file_editor).unwrap();
            pane.update(cx, |pane, cx| {
                pane.activate_item(terminal_index, true, true, window, cx);
                let dragged_tab = workspace::DraggedTab {
                    pane: cx.entity(),
                    item: file_editor.boxed_clone(),
                    ix: tab_index,
                    detail: 0,
                    is_active: false,
                };
                let handled = pane
                    .item_for_index(terminal_index)
                    .unwrap()
                    .handle_drop(pane, &dragged_tab, window, cx);
                assert!(handled);
            });
        });
        cx.run_until_parked();
        assert_eq!(draft_mentions(&input, &mut cx), [file_uri]);
        assert!(sent(&terminal, &mut cx).is_empty());
    }

    #[gpui::test]
    async fn enter_right_after_an_image_dropped_into_the_empty_box_waits_for_it(
        cx: &mut TestAppContext,
    ) {
        let (input, terminal, _view, mut cx) = open_box(cx).await;
        show(
            &prompt("⏵⏵ bypass permissions on (shift+tab to cycle) · ← for agents"),
            &terminal,
            &mut cx,
        );
        let folder = tempfile::tempdir().unwrap();
        let image = folder.path().join("shot.png");
        let png = base64::engine::general_purpose::STANDARD
            .decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==")
            .unwrap();
        std::fs::write(&image, png).unwrap();
        sent(&terminal, &mut cx);
        cx.update(|window, cx| input.update(cx, |input, cx| input.add_files(vec![image], window, cx)));
        // Before the image is in the box: it went as a bare Enter.
        cx.simulate_keystrokes("enter");
        for _ in 0..10 {
            cx.executor().advance_clock(Duration::from_millis(200));
            cx.run_until_parked();
        }
        // The mention, in two pastes (`paste_pieces`), and Enter.
        let sent = sent(&terminal, &mut cx);
        assert_eq!(sent.len(), 3, "{sent:?}");
        assert!(sent[0].contains("zed-uploads") && sent[1] == "ng ", "{sent:?}");
        assert_eq!(sent[2], "\r");
    }

    #[test]
    fn a_file_of_this_machine_leaves_the_hosts_file_of_the_same_path_alone() {
        let token = "@/opt/demo/a.txt".to_string();
        let tokens = vec![token.clone()];
        let mut parts = vec![
            ("compare @/opt/demo/a.txt with".to_string(), true),
            (" @/opt/demo/a.txt".to_string(), false),
        ];
        replace_in_own_text(&mut parts, &token, &tokens, "@/tmp/zed-uploads/a.txt");
        assert_eq!(parts[0].0, "compare @/tmp/zed-uploads/a.txt with");
        assert_eq!(parts[1].0, " @/opt/demo/a.txt");
    }

    #[gpui::test]
    async fn an_image_that_doesnt_read_goes_to_the_host_as_a_file(cx: &mut TestAppContext) {
        let (input, _terminal, _view, mut cx) = open_box(cx).await;
        input.update(&mut cx, |input, _| input.context.host = Some("devbox".into()));
        let folder = tempfile::tempdir().unwrap();
        let fake = folder.path().join("photo.png");
        std::fs::write(&fake, "not an image").unwrap();
        let real = folder.path().join("shot.png");
        let png = base64::engine::general_purpose::STANDARD
            .decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==")
            .unwrap();
        std::fs::write(&real, png).unwrap();
        assert!(reads_as_image(&real));
        assert!(!reads_as_image(&fake));
        // Only what the editor's loader takes, and only plain files.
        let cut = folder.path().join("cut.png");
        std::fs::write(&cut, b"\x89PNG").unwrap();
        assert!(!reads_as_image(&cut));
        assert!(!reads_as_image(folder.path()));
        cx.update(|window, cx| {
            input.update(cx, |input, cx| input.add_files(vec![fake.clone()], window, cx))
        });
        cx.run_until_parked();
        input.read_with(&cx, |input, _| {
            let paths: Vec<&Path> = input.local_files.iter().map(|file| file.path.as_path()).collect();
            assert_eq!(paths, [fake.as_path()]);
        });
        // A folder stays here, with a word why.
        cx.update(|window, cx| {
            input.update(cx, |input, cx| {
                input.add_files(vec![folder.path().to_path_buf()], window, cx)
            })
        });
        cx.run_until_parked();
        input.read_with(&cx, |input, _| {
            assert_eq!(input.local_files.len(), 1);
            assert_eq!(input.flash.as_deref(), Some(FOLDERS_STAY_HERE));
        });
    }

    /// A file larger than goes to the host stays out of the box, with a
    /// word why, as a folder does. Before 2026-11-18 the box took it and
    /// the message came back after Enter (a recording on 2026-11-16).
    #[gpui::test]
    async fn a_file_too_large_for_the_host_stays_out_of_the_box(cx: &mut TestAppContext) {
        let (input, _terminal, _view, mut cx) = open_box(cx).await;
        input.update(&mut cx, |input, _| input.context.host = Some("devbox".into()));
        let folder = tempfile::tempdir().unwrap();
        let large = folder.path().join("recording.m4a");
        std::fs::File::create(&large)
            .unwrap()
            .set_len(remote_upload::MAX_BYTES as u64 + 1)
            .unwrap();
        let small = folder.path().join("notes.txt");
        std::fs::write(&small, "notes").unwrap();
        cx.update(|window, cx| {
            input.update(cx, |input, cx| {
                input.add_files(vec![large.clone(), small.clone()], window, cx)
            })
        });
        cx.run_until_parked();
        input.read_with(&cx, |input, cx| {
            let paths: Vec<&Path> = input.local_files.iter().map(|file| file.path.as_path()).collect();
            assert_eq!(paths, [small.as_path()]);
            assert!(!input.text(cx).contains("recording.m4a"));
            assert_eq!(
                input.flash.as_deref(),
                Some("recording.m4a is larger than 20 MB, the most that goes to the host.")
            );
        });
        // On this machine Claude reads the file where it is.
        input.update(&mut cx, |input, _| input.context.host = None);
        cx.update(|window, cx| {
            input.update(cx, |input, cx| input.add_files(vec![large.clone()], window, cx))
        });
        cx.run_until_parked();
        input.read_with(&cx, |input, cx| assert!(input.text(cx).contains("recording.m4a")));
    }

    #[gpui::test]
    async fn a_project_file_goes_by_its_path_without_waiting_for_its_content(
        cx: &mut TestAppContext,
    ) {
        let (input, terminal, _view, mut cx) = open_box(cx).await;
        show(
            &prompt("⏵⏵ bypass permissions on (shift+tab to cycle) · ← for agents"),
            &terminal,
            &mut cx,
        );
        let project = input.read_with(&cx, |input, _| input.context.project.clone());
        let project_path = project.read_with(&cx, |project, cx| {
            let worktree = project.worktrees(cx).next().unwrap().read(cx);
            ProjectPath {
                worktree_id: worktree.id(),
                path: util::rel_path::rel_path("a.rs").into(),
            }
        });
        sent(&terminal, &mut cx);
        // Sent in the same moment, before the file could load: a big file on
        // an SSH host would hold the message for long.
        cx.update(|window, cx| {
            input.update(cx, |input, cx| {
                input.add_project_files(vec![project_path], window, cx);
                input.send(false, window, cx);
                assert!(input.held_keys.is_none(), "the message waited for the file");
            })
        });
        for _ in 0..5 {
            cx.executor().advance_clock(Duration::from_millis(200));
            cx.run_until_parked();
        }
        assert_eq!(sent(&terminal, &mut cx), ["@a.rs ", "\r"]);
    }

    #[gpui::test]
    async fn dropped_files_are_mentioned_by_their_paths(cx: &mut TestAppContext) {
        let (input, terminal, _view, mut cx) = open_box(cx).await;
        show(
            &prompt("⏵⏵ bypass permissions on (shift+tab to cycle) · ← for agents"),
            &terminal,
            &mut cx,
        );
        cx.simulate_input("read");
        cx.update(|window, cx| {
            input.update(cx, |input, cx| {
                input.add_files(vec![PathBuf::from("/tmp/my notes.txt")], window, cx)
            })
        });
        sent(&terminal, &mut cx);
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        // The space after the final mention closes Claude's file list, which
        // would take the Enter.
        assert_eq!(
            sent(&terminal, &mut cx),
            ["read @\"/tmp/my notes.txt\" ", "\r"]
        );
    }
}
