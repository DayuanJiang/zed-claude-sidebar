//! What the programs in a kept shell say about their work, and what the
//! keeper sees itself, for the sidebar's row of the terminal: the Program
//! Status Protocol (OSC 7501, <https://www.superlogical.com/rex/docs/build/program-status>,
//! revision 0.4), the notifications and progress programs send without it
//! (OSC 9, 777 and 99; OSC 9;4), shell prompt marks (OSC 133), and a command
//! that ran for a while and ended. The keeper writes the outcome to
//! `status/<id>` (see [`Summary::text`]).

use base64::Engine as _;
use std::time::{Duration, Instant, SystemTime};

/// A whole sequence, `OSC` through `ST`, may take this many bytes.
const SEQUENCE_LIMIT: usize = 4096;
/// The protocol's least, and this keeper's, number of records per terminal.
const RECORDS: usize = 64;
/// A command that ends sooner isn't worth telling about.
const LONG_COMMAND: Duration = Duration::from_secs(10);
/// A command that ends this soon after a key went to it was ended by you, as
/// `:q` in vim.
const ENDED_BY_YOU: Duration = Duration::from_secs(2);
/// How long after a command ended the shell's exit code mark may come.
const EXIT_CODE_WAIT: Duration = Duration::from_secs(2);

/// The query a supporting terminal answers with [`QUERY_REPLY`].
pub const QUERY_REPLY: &[u8] = b"\x1b]7501;?\x1b\\";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Idle,
    Done,
    Working,
    Error,
    Blocked,
}

impl State {
    fn parse(text: &str) -> Option<State> {
        Some(match text {
            "idle" => State::Idle,
            "working" => State::Working,
            "done" => State::Done,
            "blocked" => State::Blocked,
            "error" => State::Error,
            _ => return None,
        })
    }

    fn name(self) -> &'static str {
        match self {
            State::Idle => "idle",
            State::Working => "working",
            State::Done => "done",
            State::Blocked => "blocked",
            State::Error => "error",
        }
    }

    /// Which wins when records disagree: the user's part first.
    fn urgency(self) -> u8 {
        match self {
            State::Idle => 0,
            State::Done => 1,
            State::Working => 2,
            State::Error => 3,
            State::Blocked => 4,
        }
    }

    /// Lasts past its program and the next prompt, until you look.
    fn kept(self) -> bool {
        matches!(self, State::Done | State::Error)
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
struct Record {
    id: String,
    state: Option<State>,
    kind: Option<&'static str>,
    progress: Option<u8>,
    app: Option<String>,
    msg: Option<String>,
    updated: u64,
}

/// What the sidebar's row shows.
#[derive(Clone, Debug, PartialEq)]
pub struct Summary {
    pub state: State,
    /// With `Blocked`: permission, question or auth.
    pub kind: Option<&'static str>,
    pub progress: Option<u8>,
    pub app: Option<String>,
    pub msg: Option<String>,
    /// For a command that ended: its command line and how long it ran.
    pub command: Option<String>,
    pub ran: Option<Duration>,
    pub since: SystemTime,
}

impl Summary {
    /// `key=value` lines, `msg` last; nothing in them holds a control
    /// character.
    pub fn text(&self) -> String {
        let seconds = |time: SystemTime| {
            time.duration_since(SystemTime::UNIX_EPOCH)
                .map_or(0, |since| since.as_secs())
        };
        format!(
            "state={}\nkind={}\nprogress={}\napp={}\nsince={}\nran={}\ncommand={}\nmsg={}\n",
            self.state.name(),
            self.kind.unwrap_or(""),
            self.progress.map(|progress| progress.to_string()).unwrap_or_default(),
            self.app.as_deref().unwrap_or(""),
            seconds(self.since),
            self.ran.map(|ran| ran.as_secs().to_string()).unwrap_or_default(),
            self.command.as_deref().map(clean).unwrap_or_default(),
            self.msg.as_deref().map(clean).unwrap_or_default(),
        )
    }
}

/// A finished command or a notification: a record of its own, which the
/// protocol's reports don't replace.
#[derive(Clone, Debug, PartialEq)]
struct Notice {
    state: State,
    msg: Option<String>,
    command: Option<String>,
    ran: Option<Duration>,
    at: Instant,
}

/// What a sequence asks of the keeper.
#[derive(Debug, PartialEq)]
pub enum Reply {
    None,
    /// `OSC 7501 ; ?`: answer with [`QUERY_REPLY`].
    Query,
}

#[derive(Default)]
pub struct Status {
    scanner: Scanner,
    records: Vec<Record>,
    /// A report came, so OSC 9;4 no longer stands in for one (the
    /// protocol's advice).
    reported: bool,
    progress: Option<(State, Option<u8>)>,
    notice: Option<Notice>,
    /// The command in front of the shell, its command line and since when.
    command: Option<(String, Instant)>,
    /// When a key last went to the shell.
    input_at: Option<Instant>,
    /// The exit code the shell marked last (`OSC 133 ; D ; code`), and when.
    exit_mark: Option<(i32, Instant)>,
    sequence: u64,
    summary: Option<Summary>,
    changed: bool,
}

impl Status {
    /// Reads the shell's output, and tells whether it asked whether the
    /// terminal takes reports.
    pub fn feed(&mut self, bytes: &[u8]) -> Reply {
        let mut reply = Reply::None;
        for sequence in self.scanner.scan(bytes) {
            match sequence {
                Sequence::Osc(body) => {
                    if self.osc(&body) == Reply::Query {
                        reply = Reply::Query;
                    }
                }
                Sequence::FullReset => {
                    self.records.clear();
                    self.progress = None;
                    self.reported = false;
                    self.update();
                }
            }
        }
        reply
    }

    fn osc(&mut self, body: &[u8]) -> Reply {
        let Ok(body) = std::str::from_utf8(body) else {
            return Reply::None;
        };
        let (number, rest) = body.split_once(';').unwrap_or((body, ""));
        match number {
            "7501" if rest.trim() == "?" => return Reply::Query,
            "7501" => self.report(rest),
            "9" => match rest.strip_prefix("4;") {
                Some(progress) => self.old_progress(progress),
                // ConEmu's other commands, as `9;1;…`, aren't messages.
                None if rest
                    .split(';')
                    .next()
                    .is_some_and(|first| !first.is_empty() && first.bytes().all(|byte| byte.is_ascii_digit())) => {}
                None => self.notify(rest),
            },
            "777" => {
                let mut parts = rest.splitn(3, ';');
                if parts.next() == Some("notify") {
                    let title = parts.next().unwrap_or("");
                    let text = parts.next().unwrap_or("");
                    match (title.trim().is_empty(), text.trim().is_empty()) {
                        (false, false) => self.notify(&format!("{title}: {text}")),
                        (true, _) => self.notify(text),
                        (_, true) => self.notify(title),
                    }
                }
            }
            "99" => {
                // kitty: metadata, then the payload, base64 with `e=1`; a
                // message in parts (`d=0`) shows once it's whole, which this
                // doesn't follow.
                let (metadata, payload) = rest.split_once(';').unwrap_or(("", rest));
                if metadata.split(':').any(|pair| pair == "d=0") {
                    return Reply::None;
                }
                if metadata.split(':').any(|pair| pair == "e=1") {
                    if let Some(text) = decode(payload, 2048) {
                        self.notify(&text);
                    }
                } else {
                    self.notify(payload);
                }
            }
            "133" => {
                let mut parts = rest.split(';');
                match parts.next() {
                    Some(mark) if mark.starts_with('A') => self.prompt(),
                    Some(mark) if mark.starts_with('D') => {
                        let code = parts.next().and_then(|code| code.trim().parse().ok()).unwrap_or(0);
                        self.exit_mark(code, Instant::now());
                    }
                    _ => {}
                }
            }
            _ => {}
        }
        Reply::None
    }

    /// One report; anything wrong in it drops it whole.
    fn report(&mut self, body: &str) {
        let Some(record) = parse_report(body) else {
            return;
        };
        self.reported = true;
        self.progress = None;
        let Some(state) = record.state else {
            // `clear`: the record and those beneath it, or every record.
            if record.id.is_empty() {
                self.records.clear();
            } else {
                let prefix = format!("{}/", record.id);
                self.records
                    .retain(|kept| kept.id != record.id && !kept.id.starts_with(&prefix));
            }
            self.update();
            return;
        };
        self.sequence += 1;
        let record = Record {
            state: Some(state),
            updated: self.sequence,
            ..record
        };
        match self.records.iter_mut().find(|kept| kept.id == record.id) {
            Some(kept) => *kept = record,
            None => {
                if self.records.len() >= RECORDS
                    && let Some(oldest) = self
                        .records
                        .iter()
                        .enumerate()
                        .min_by_key(|(_, kept)| kept.updated)
                        .map(|(index, _)| index)
                {
                    self.records.remove(oldest);
                }
                self.records.push(record);
            }
        }
        self.update();
    }

    /// `OSC 9 ; 4 ; state ; progress`, as ConEmu has it.
    fn old_progress(&mut self, body: &str) {
        if self.reported {
            return;
        }
        let mut parts = body.split(';');
        let state = parts.next().unwrap_or("");
        let progress = parts
            .next()
            .and_then(|progress| progress.trim().parse::<u8>().ok())
            .filter(|progress| *progress <= 100);
        self.progress = match state {
            "1" => Some((State::Working, progress)),
            "2" => Some((State::Error, None)),
            "3" | "4" => Some((State::Working, None)),
            _ => None,
        };
        self.update();
    }

    fn notify(&mut self, text: &str) {
        let text = clean(text);
        if text.is_empty() {
            return;
        }
        self.notice = Some(Notice {
            state: State::Done,
            msg: Some(text.chars().take(2048).collect()),
            command: None,
            ran: None,
            at: Instant::now(),
        });
        self.update();
    }

    /// A new prompt: what worked or waited is over (the protocol's lifetime
    /// rule).
    fn prompt(&mut self) {
        let before = self.records.len();
        self.records.retain(|record| record.state.is_some_and(State::kept));
        if self.records.len() != before {
            self.update();
        }
    }

    fn exit_mark(&mut self, code: i32, now: Instant) {
        self.exit_mark = Some((code, now));
        // The mark comes with the prompt after the command, which the keeper
        // may have seen end already.
        if code != 0
            && let Some(notice) = &mut self.notice
            && notice.command.is_some()
            && notice.state == State::Done
            && now.saturating_duration_since(notice.at) <= EXIT_CODE_WAIT
        {
            notice.state = State::Error;
            notice.msg = Some(format!("exit code {code}"));
            self.update();
        }
    }

    /// The keeper saw what runs in front of the shell: `command` with its
    /// command line, or the shell itself.
    pub fn foreground(&mut self, command: Option<String>, now: Instant) {
        match (command, self.command.take()) {
            (Some(line), None) => self.command = Some((line, now)),
            (Some(line), Some((before, since))) => {
                // Another command in front without the shell between.
                self.command = Some(if line == before { (before, since) } else { (line, now) });
            }
            (None, Some((line, since))) => {
                // What the command reported working or waiting on is over,
                // as when its process ends.
                self.records.retain(|record| record.state.is_some_and(State::kept));
                let ran = now.saturating_duration_since(since);
                let by_you = self
                    .input_at
                    .is_some_and(|at| now.saturating_duration_since(at) < ENDED_BY_YOU);
                if ran >= LONG_COMMAND && !by_you {
                    let failed = self
                        .exit_mark
                        .filter(|(code, at)| *code != 0 && now.saturating_duration_since(*at) <= EXIT_CODE_WAIT)
                        .map(|(code, _)| code);
                    self.notice = Some(Notice {
                        state: if failed.is_some() { State::Error } else { State::Done },
                        msg: failed.map(|code| format!("exit code {code}")),
                        command: Some(line),
                        ran: Some(ran),
                        at: now,
                    });
                }
                self.update();
            }
            (None, None) => {}
        }
    }

    /// A key went to the shell: what was done or failed has been seen.
    pub fn input(&mut self, now: Instant) {
        self.input_at = Some(now);
        let before = (self.records.len(), self.notice.is_some());
        self.records.retain(|record| !record.state.is_some_and(State::kept));
        self.notice = None;
        if (self.records.len(), self.notice.is_some()) != before {
            self.update();
        }
    }

    fn update(&mut self) {
        let summary = self.summarize();
        if summary.as_ref().map(without_time) != self.summary.as_ref().map(without_time) {
            self.summary = summary;
            self.changed = true;
        }
    }

    fn summarize(&self) -> Option<Summary> {
        let since = SystemTime::now();
        let mut best: Option<Summary> = None;
        let consider = |summary: Summary, best: &mut Option<Summary>| {
            if best
                .as_ref()
                .is_none_or(|best| summary.state.urgency() >= best.state.urgency())
            {
                *best = Some(summary);
            }
        };
        let mut records: Vec<&Record> = self.records.iter().collect();
        records.sort_by_key(|record| record.updated);
        for record in records {
            let Some(state) = record.state else {
                continue;
            };
            consider(
                Summary {
                    state,
                    kind: record.kind.filter(|_| state == State::Blocked),
                    progress: record.progress,
                    app: record.app.clone().or_else(|| self.inherited_app(&record.id)),
                    msg: record.msg.clone(),
                    command: None,
                    ran: None,
                    since,
                },
                &mut best,
            );
        }
        if let Some((state, progress)) = self.progress {
            consider(
                Summary {
                    state,
                    kind: None,
                    progress,
                    app: None,
                    msg: None,
                    command: None,
                    ran: None,
                    since,
                },
                &mut best,
            );
        }
        if let Some(notice) = &self.notice {
            consider(
                Summary {
                    state: notice.state,
                    kind: None,
                    progress: None,
                    app: None,
                    msg: notice.msg.clone(),
                    command: notice.command.clone(),
                    ran: notice.ran,
                    since,
                },
                &mut best,
            );
        }
        best.filter(|best| best.state != State::Idle || best.msg.is_some())
    }

    /// A record without `app` takes its nearest ancestor's.
    fn inherited_app(&self, id: &str) -> Option<String> {
        let mut id = id;
        while !id.is_empty() {
            id = id.rsplit_once('/').map_or("", |(parent, _)| parent);
            if let Some(app) = self
                .records
                .iter()
                .find(|record| record.id == id)
                .and_then(|record| record.app.clone())
            {
                return Some(app);
            }
        }
        None
    }

    pub fn changed(&self) -> bool {
        self.changed
    }

    /// The summary to write, once after each change; `None` when there is
    /// nothing to tell, which removes the file.
    pub fn take_change(&mut self) -> Option<Option<Summary>> {
        if !self.changed {
            return None;
        }
        self.changed = false;
        Some(self.summary.clone())
    }
}

fn without_time(summary: &Summary) -> Summary {
    Summary {
        since: SystemTime::UNIX_EPOCH,
        ..summary.clone()
    }
}

/// A report's `key=value` pairs, as the protocol's grammar has them; `None`
/// for one to drop whole. A `clear` comes back without a state.
fn parse_report(body: &str) -> Option<Record> {
    if body.len() + 9 > SEQUENCE_LIMIT {
        return None;
    }
    let mut pairs: Vec<(&str, &str)> = Vec::new();
    for pair in body.split(':') {
        let Some((key, value)) = pair.split_once('=') else {
            continue;
        };
        let (key, value) = (key.trim(), value.trim());
        let key_ok = !key.is_empty() && key.len() <= 16 && key.bytes().all(|byte| byte.is_ascii_lowercase());
        let value_ok = value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_.,+/=-".contains(&byte));
        if !key_ok || !value_ok {
            continue;
        }
        // The last of a repeated key wins.
        pairs.retain(|(kept, _)| *kept != key);
        pairs.push((key, value));
    }
    let value = |key: &str| pairs.iter().find(|(kept, _)| *kept == key).map(|(_, value)| *value);
    let state = match value("state")? {
        "clear" => None,
        state => Some(State::parse(state)?),
    };
    let id = match value("id") {
        None => String::new(),
        Some(id) => {
            let segments: Vec<&str> = id.split('/').collect();
            let valid = id.len() <= 128
                && segments.len() <= 8
                && segments.iter().all(|segment| {
                    (1..=32).contains(&segment.len())
                        && segment
                            .bytes()
                            .all(|byte| byte.is_ascii_alphanumeric() || b"_.+-".contains(&byte))
                });
            if !valid {
                return None;
            }
            id.to_string()
        }
    };
    let text = |key: &str, encoded: usize, decoded: usize| -> Result<Option<String>, ()> {
        match value(key) {
            None => Ok(None),
            Some(value) if value.len() > encoded => Err(()),
            Some(value) => decode(value, decoded).map(Some).ok_or(()),
        }
    };
    let msg = text("msg", 2732, 2048).ok()?;
    // Titles are for programs with several records; the row has its own.
    text("title", 256, 192).ok()?;
    let app = value("app").filter(|app| {
        (1..=32).contains(&app.len())
            && app
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"_.+-".contains(&byte))
    });
    let kind = match (state, value("kind")) {
        (Some(State::Blocked), Some("permission")) => Some("permission"),
        (Some(State::Blocked), Some("question")) => Some("question"),
        (Some(State::Blocked), Some("auth")) => Some("auth"),
        _ => None,
    };
    let progress = value("progress")
        .filter(|_| matches!(state, Some(State::Working | State::Blocked)))
        .filter(|progress| progress.bytes().all(|byte| byte.is_ascii_digit()) && progress.len() <= 3)
        .and_then(|progress| progress.parse::<u8>().ok())
        .filter(|progress| *progress <= 100);
    Some(Record {
        id,
        state,
        kind,
        progress,
        app: app.map(str::to_string),
        msg,
        updated: 0,
    })
}

/// Standard base64 of UTF-8 with optional padding, at most `limit` bytes,
/// without control characters.
fn decode(text: &str, limit: usize) -> Option<String> {
    let trimmed = text.trim_end_matches('=');
    let bytes = base64::engine::general_purpose::STANDARD_NO_PAD
        .decode(trimmed)
        .ok()?;
    if bytes.len() > limit {
        return None;
    }
    let text = String::from_utf8(bytes).ok()?;
    if text.chars().any(char::is_control) {
        return None;
    }
    Some(clean(&text))
}

/// Whether input from a tab is someone's keys or mouse, and not its
/// terminal's answer to a query (cursor position, attributes, colors, modes)
/// nor a focus report.
pub fn is_key_input(bytes: &[u8]) -> bool {
    match bytes {
        [0x1b, b']' | b'P' | b'_', ..] => false,
        [0x1b, b'[', rest @ ..] => {
            let Some(last) = rest.last() else {
                return true;
            };
            let parameters = &rest[..rest.len() - 1];
            let answer = match last {
                b'R' => parameters.contains(&b';'),
                b'c' | b'n' | b'y' | b't' => true,
                b'I' | b'O' => parameters.is_empty(),
                _ => false,
            };
            !answer
        }
        _ => true,
    }
}

/// Text from a program, for a line outside the terminal: no control
/// characters, nor the invisible ones that turn text around.
pub fn clean(text: &str) -> String {
    text.chars()
        .filter(|character| {
            !character.is_control()
                && !matches!(
                    character,
                    '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{2069}' | '\u{feff}'
                )
        })
        .collect::<String>()
        .trim()
        .to_string()
}

enum Sequence {
    Osc(Vec<u8>),
    FullReset,
}

#[derive(Default, Clone, Copy, PartialEq, Eq)]
enum ScanState {
    #[default]
    Ground,
    Escape,
    Osc,
    OscEscape,
    /// A DCS, APC, PM or SOS string, whose insides aren't sequences of their
    /// own, as tmux's passthrough of OSC 9.
    Skip,
    SkipEscape,
}

/// Finds the OSC sequences and full resets in output that comes in pieces.
#[derive(Default)]
struct Scanner {
    state: ScanState,
    body: Vec<u8>,
    too_long: bool,
}

impl Scanner {
    fn scan(&mut self, bytes: &[u8]) -> Vec<Sequence> {
        let mut found = Vec::new();
        for &byte in bytes {
            self.state = match (self.state, byte) {
                // CAN and SUB end any sequence.
                (_, 0x18 | 0x1a) => ScanState::Ground,
                (ScanState::Ground, 0x1b) => ScanState::Escape,
                (ScanState::Ground, _) => ScanState::Ground,
                (ScanState::Escape, b']') => {
                    self.body.clear();
                    self.too_long = false;
                    ScanState::Osc
                }
                (ScanState::Escape, b'P' | b'_' | b'^' | b'X') => ScanState::Skip,
                (ScanState::Escape, b'c') => {
                    found.push(Sequence::FullReset);
                    ScanState::Ground
                }
                (ScanState::Escape, 0x1b) => ScanState::Escape,
                (ScanState::Escape, _) => ScanState::Ground,
                (ScanState::Osc, 0x07) => {
                    self.finish(&mut found);
                    ScanState::Ground
                }
                (ScanState::Osc, 0x1b) => ScanState::OscEscape,
                (ScanState::Osc, _) => {
                    if self.body.len() < SEQUENCE_LIMIT {
                        self.body.push(byte);
                    } else {
                        self.too_long = true;
                    }
                    ScanState::Osc
                }
                (ScanState::OscEscape, b'\\') => {
                    self.finish(&mut found);
                    ScanState::Ground
                }
                // An escape that starts something else ends the OSC unfinished.
                (ScanState::OscEscape, b']') => {
                    self.body.clear();
                    self.too_long = false;
                    ScanState::Osc
                }
                (ScanState::OscEscape, _) => ScanState::Ground,
                (ScanState::Skip, 0x1b) => ScanState::SkipEscape,
                (ScanState::Skip, _) => ScanState::Skip,
                (ScanState::SkipEscape, b'\\') => ScanState::Ground,
                (ScanState::SkipEscape, _) => ScanState::Skip,
            };
        }
        found
    }

    fn finish(&mut self, found: &mut Vec<Sequence>) {
        if !self.too_long {
            found.push(Sequence::Osc(std::mem::take(&mut self.body)));
        }
        self.body.clear();
        self.too_long = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn b64(text: &str) -> String {
        base64::engine::general_purpose::STANDARD.encode(text)
    }

    fn state(status: &Status) -> Option<State> {
        status.summary.as_ref().map(|summary| summary.state)
    }

    #[test]
    fn reports_come_through_in_pieces_with_either_ending() {
        let mut status = Status::default();
        let report = format!("\x1b]7501;state=blocked:kind=permission:app=terraform:msg={}\x1b\\", b64("Apply 3?"));
        for byte in report.as_bytes() {
            assert_eq!(status.feed(&[*byte]), Reply::None);
        }
        let summary = status.summary.clone().unwrap();
        assert_eq!(summary.state, State::Blocked);
        assert_eq!(summary.kind, Some("permission"));
        assert_eq!(summary.app.as_deref(), Some("terraform"));
        assert_eq!(summary.msg.as_deref(), Some("Apply 3?"));
        status.feed(b"\x1b]7501;state=working:progress=42\x07");
        assert_eq!(state(&status), Some(State::Working));
        assert_eq!(status.summary.as_ref().unwrap().progress, Some(42));
        assert_eq!(status.feed(b"\x1b]7501;?\x07"), Reply::Query);
    }

    #[test]
    fn a_report_with_anything_wrong_goes_whole() {
        let mut status = Status::default();
        // A control character in the message, an unknown state, a bad id.
        status.feed(format!("\x1b]7501;state=done:msg={}\x07", b64("a\nb")).as_bytes());
        status.feed(b"\x1b]7501;state=paused\x07");
        status.feed(b"\x1b]7501;state=done:id=a//b\x07");
        status.feed(format!("\x1b]7501;state=done:msg={}\x07", "A".repeat(5000)).as_bytes());
        assert_eq!(status.summary, None);
        // A malformed pair alone is skipped.
        status.feed(b"\x1b]7501;state=done:bad pair:kind=permission\x07");
        assert_eq!(state(&status), Some(State::Done));
        assert_eq!(status.summary.as_ref().unwrap().kind, None);
    }

    #[test]
    fn the_most_urgent_record_shows_and_clear_takes_children() {
        let mut status = Status::default();
        status.feed(b"\x1b]7501;state=idle:app=cargo\x07");
        status.feed(b"\x1b]7501;state=working:id=build\x07");
        status.feed(b"\x1b]7501;state=blocked:id=build/test:kind=question\x07");
        let summary = status.summary.clone().unwrap();
        assert_eq!(summary.state, State::Blocked);
        assert_eq!(summary.app.as_deref(), Some("cargo"));
        status.feed(b"\x1b]7501;state=clear:id=build\x07");
        assert_eq!(status.summary, None);
        status.feed(b"\x1b]7501;state=done:id=x\x07\x1b]7501;state=working:id=y\x07");
        assert_eq!(state(&status), Some(State::Working));
        // A new prompt drops what worked or waited, not what is done.
        status.feed(b"\x1b]133;A\x07");
        assert_eq!(state(&status), Some(State::Done));
        status.feed(b"\x1bc");
        assert_eq!(status.summary, None);
    }

    #[test]
    fn records_are_capped_by_age() {
        let mut status = Status::default();
        for index in 0..70 {
            status.feed(format!("\x1b]7501;state=working:id=r{index}\x07").as_bytes());
        }
        assert_eq!(status.records.len(), RECORDS);
        assert!(!status.records.iter().any(|record| record.id == "r0"));
    }

    #[test]
    fn notifications_and_old_progress_stand_in_until_a_report() {
        let mut status = Status::default();
        status.feed(b"\x1b]9;4;1;30\x07");
        assert_eq!(status.summary.as_ref().unwrap().progress, Some(30));
        status.feed(b"\x1b]9;Codex: turn complete\x07");
        assert_eq!(state(&status), Some(State::Working));
        status.feed(b"\x1b]9;4;0\x07");
        let summary = status.summary.clone().unwrap();
        assert_eq!(summary.state, State::Done);
        assert_eq!(summary.msg.as_deref(), Some("Codex: turn complete"));
        status.feed(b"\x1b]777;notify;Build;finished\x07");
        assert_eq!(status.summary.as_ref().unwrap().msg.as_deref(), Some("Build: finished"));
        status.feed(format!("\x1b]99;e=1;{}\x1b\\", b64("kitty says")).as_bytes());
        assert_eq!(status.summary.as_ref().unwrap().msg.as_deref(), Some("kitty says"));
        // tmux's passthrough of OSC 9 isn't OSC 9 to this terminal.
        let mut other = Status::default();
        other.feed(b"\x1bPtmux;\x1b\x1b]9;inside\x07\x1b\\");
        assert_eq!(other.summary, None);
        // After a report, OSC 9;4 doesn't count.
        status.input(Instant::now());
        status.feed(b"\x1b]7501;state=idle\x07\x1b]9;4;1;50\x07");
        assert_eq!(status.summary, None);
    }

    #[test]
    fn a_long_command_that_ends_is_done_or_failed() {
        let start = Instant::now();
        let mut status = Status::default();
        status.foreground(Some("cargo build --release".into()), start);
        status.foreground(None, start + Duration::from_secs(5));
        assert_eq!(status.summary, None, "a short command isn't told about");
        status.foreground(Some("cargo build".into()), start + Duration::from_secs(10));
        status.foreground(None, start + Duration::from_secs(25));
        let summary = status.summary.clone().unwrap();
        assert_eq!(summary.state, State::Done);
        assert_eq!(summary.command.as_deref(), Some("cargo build"));
        assert_eq!(summary.ran, Some(Duration::from_secs(15)));
        // The shell's exit code mark comes right after.
        status.exit_mark(101, start + Duration::from_secs(26));
        assert_eq!(state(&status), Some(State::Error));
        status.input(start + Duration::from_secs(30));
        assert_eq!(status.summary, None, "a key means you saw it");
        // One you ended yourself, as with :q.
        status.foreground(Some("vim notes".into()), start + Duration::from_secs(40));
        status.input(start + Duration::from_secs(99));
        status.foreground(None, start + Duration::from_secs(100));
        assert_eq!(status.summary, None);
    }

    #[test]
    fn answers_and_focus_reports_are_no_keys() {
        assert!(is_key_input(b"ls\r"));
        assert!(is_key_input(b"\x1b[A"));
        assert!(is_key_input(b"\x1b[1;5C"));
        assert!(is_key_input(b"\x1b"));
        assert!(!is_key_input(b"\x1b[12;40R"));
        assert!(!is_key_input(b"\x1b[?62;22c"));
        assert!(!is_key_input(b"\x1b]11;rgb:ffff/ffff/ffff\x1b\\"));
        assert!(!is_key_input(b"\x1b[I"));
        assert!(!is_key_input(b"\x1b[?2004;1$y"));
    }

    #[test]
    fn the_summary_text_is_lines_without_control_characters() {
        let mut status = Status::default();
        status.feed(format!("\x1b]7501;state=done:msg={}\x07", b64("all \u{202e}set")).as_bytes());
        let text = status.take_change().unwrap().unwrap().text();
        assert!(text.starts_with("state=done\n"), "{text}");
        assert!(text.ends_with("msg=all set\n"), "{text}");
        assert_eq!(status.take_change(), None);
    }
}
