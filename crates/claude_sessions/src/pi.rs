//! Sessions of pi (earendil-works/pi), the second coding agent the sidebar
//! knows. pi keeps a session as a JSONL file whose first line names its id
//! and folder (see [`session_dirs`]) and records nothing about the sessions
//! that run; the sidebar's pi extension (`zed-sidebar.ts` in the sidebar
//! crate) writes one file per running pi to `<agent dir>/zed/running/<pid>.json`.

use crate::{
    Agent, ClaudeSession, JobState, LiveSession, LiveStatus, Reported, ReportedCommand,
    SessionStats, one_line_title,
};
use collections::HashMap;
use serde::Deserialize;
use std::{
    io::{Read as _, Seek as _, SeekFrom},
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};
use util::ResultExt as _;

/// pi's agent folder on this machine: `PI_CODING_AGENT_DIR`, or
/// `~/.pi/agent`.
pub fn agent_dir() -> PathBuf {
    std::env::var_os("PI_CODING_AGENT_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| util::paths::home_dir().join(".pi").join("agent"))
}

/// A folder pi keeps session files in.
#[derive(Clone, Debug, PartialEq)]
pub struct SessionDir {
    pub path: PathBuf,
    /// The default folder has one folder per working folder
    /// ([`session_folder_name`]); one you chose has the files themselves,
    /// told apart by the folder in their first line (pi 1.5.0,
    /// `SessionManager.create`).
    pub by_folder: bool,
}

/// Where pi keeps sessions, as pi 1.5.0 decides it:
/// `PI_CODING_AGENT_SESSION_DIR`, then an absolute `sessionDir` in the
/// global settings, then `<agent dir>/sessions`. A relative `sessionDir` and
/// one set in a project's settings are left out (see DESIGN.md).
pub fn session_dir(agent_dir: &Path, env_dir: Option<PathBuf>) -> SessionDir {
    if let Some(path) = env_dir.filter(|path| path.is_absolute()) {
        return SessionDir {
            path,
            by_folder: false,
        };
    }
    let configured = std::fs::read(agent_dir.join("settings.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
        .and_then(|settings| settings.get("sessionDir")?.as_str().map(PathBuf::from))
        .filter(|path| path.is_absolute());
    match configured {
        Some(path) => SessionDir {
            path,
            by_folder: false,
        },
        None => SessionDir {
            path: agent_dir.join("sessions"),
            by_folder: true,
        },
    }
}

/// The folder pi keeps the sessions of `cwd` in, under the default session
/// folder, named as pi 1.5.0 names it (`getDefaultSessionDirPath`).
pub fn session_folder_name(cwd: &str) -> String {
    let trimmed = cwd
        .strip_prefix('/')
        .or_else(|| cwd.strip_prefix('\\'))
        .unwrap_or(cwd);
    format!("--{}--", trimmed.replace(['/', '\\', ':'], "-"))
}

/// Whether `id` is one pi takes for `--session-id` (pi 1.5.0
/// `assertValidSessionId`): letters, digits, `.`, `_` and `-`, starting and
/// ending with a letter or digit. Only such ids go into a command line.
pub fn valid_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    let edge_ok = |byte: Option<&u8>| byte.is_some_and(|byte| byte.is_ascii_alphanumeric());
    !id.is_empty()
        && id.len() <= 128
        && edge_ok(bytes.first())
        && edge_ok(bytes.last())
        && bytes
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
}

/// What the running file of a pi says, as the extension writes it.
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct PiRunning {
    /// The file's format, 1 for now.
    pub format: u32,
    /// pi's version, such as "1.5.0".
    pub version: Option<String>,
    pub pid: u32,
    /// Milliseconds since the epoch the process started.
    pub started_at: Option<u64>,
    /// The name of the tmux server the sidebar keeps this pi in (its attach
    /// name); none for a pi that runs in a terminal of its own.
    pub keep: Option<String>,
    pub session_id: String,
    pub session_file: Option<String>,
    pub cwd: String,
    pub name: Option<String>,
    /// "working", "idle", "blocked", "done" or "error".
    pub state: String,
    /// What a "blocked" pi asks, or the first line of an "error".
    pub detail: Option<String>,
    /// Milliseconds since the epoch.
    pub state_since: Option<u64>,
    /// "provider/model id".
    pub model: Option<String>,
    pub thinking: Option<String>,
    /// The models pi offers, as "provider/model id".
    pub models: Vec<String>,
    pub commands: Vec<PiCommand>,
    pub context: Option<PiContext>,
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct PiCommand {
    pub name: String,
    pub description: String,
    /// "extension", "prompt" or "skill" as `pi.getCommands()` says, or
    /// "zed" for pi's own commands the extension runs through its API.
    pub source: String,
}

/// `ctx.getContextUsage()`.
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct PiContext {
    pub tokens: Option<u64>,
    pub context_window: Option<u64>,
}

fn from_millis(millis: u64) -> SystemTime {
    SystemTime::UNIX_EPOCH + Duration::from_millis(millis)
}

impl PiRunning {
    pub fn live_session(&self, host: Option<&str>) -> LiveSession {
        let status = match self.state.as_str() {
            "working" => LiveStatus::Working,
            "blocked" => LiveStatus::NeedsInput,
            _ => LiveStatus::Idle,
        };
        // How a turn ended, in the fields `turn_end` in the sidebar reads
        // from a background Claude session's job file.
        let job = match self.state.as_str() {
            "done" => Some(JobState {
                state: Some("done".into()),
                tempo: Some("idle".into()),
                ..JobState::default()
            }),
            "error" => Some(JobState {
                state: Some("failed".into()),
                tempo: Some("idle".into()),
                detail: self.detail.clone(),
                ..JobState::default()
            }),
            "blocked" => Some(JobState {
                state: Some("blocked".into()),
                tempo: Some("blocked".into()),
                needs: Some(
                    self.detail
                        .clone()
                        .filter(|detail| !detail.trim().is_empty())
                        .unwrap_or_else(|| "pi is waiting for your answer".into()),
                ),
                ..JobState::default()
            }),
            _ => None,
        }
        .map(|job| JobState {
            updated_at: self.state_since.map(from_millis),
            ..job
        });
        LiveSession {
            pid: self.pid,
            status,
            status_since: self.state_since.map(from_millis),
            cwd: PathBuf::from(&self.cwd),
            started_at: self.started_at.map(from_millis),
            host: host.map(str::to_string),
            background: self.keep.is_some(),
            name: self.name.clone(),
            running_command: false,
            job_id: self.keep.clone().unwrap_or_default(),
            tmux: None,
            version: self.version.clone(),
            job,
            wakeup_at: None,
            agent: Agent::Pi,
            plain: false,
            name_derived: false,
            reported: Some(Reported {
                session_file: self.session_file.as_ref().map(PathBuf::from),
                model: self.model.clone(),
                thinking: self.thinking.clone(),
                models: self.models.clone(),
                commands: self
                    .commands
                    .iter()
                    .map(|command| ReportedCommand {
                        name: command.name.clone(),
                        description: command.description.clone(),
                        source: command.source.clone(),
                    })
                    .collect(),
                context_tokens: self.context.as_ref().and_then(|context| context.tokens),
                context_window: self
                    .context
                    .as_ref()
                    .and_then(|context| context.context_window),
                activity: None,
            }),
        }
    }
}

/// The running pis of `lines`, one running file per line, by session id.
/// The newest file wins when two name a session.
pub fn parse_running(lines: &str, host: Option<&str>) -> HashMap<String, LiveSession> {
    let mut found: HashMap<String, (u64, LiveSession)> = HashMap::default();
    for line in lines.lines() {
        let Ok(running) = serde_json::from_str::<PiRunning>(line.trim()) else {
            continue;
        };
        if running.session_id.is_empty() || running.pid == 0 {
            continue;
        }
        let since = running.state_since.unwrap_or(0);
        if found
            .get(&running.session_id)
            .is_some_and(|(newer, _)| *newer > since)
        {
            continue;
        }
        found.insert(
            running.session_id.clone(),
            (since, running.live_session(host)),
        );
    }
    found
        .into_iter()
        .map(|(id, (_, live))| (id, live))
        .collect()
}

#[derive(Deserialize)]
struct Header {
    #[serde(rename = "type")]
    kind: String,
    id: String,
    timestamp: Option<String>,
    cwd: String,
    #[serde(rename = "parentSession")]
    parent_session: Option<String>,
}

#[derive(Deserialize)]
struct Entry {
    #[serde(rename = "type")]
    kind: String,
    timestamp: Option<String>,
    name: Option<String>,
    #[serde(rename = "modelId")]
    model_id: Option<String>,
    message: Option<Message>,
}

#[derive(Deserialize)]
struct Message {
    role: String,
    content: Option<serde_json::Value>,
}

/// The text of a message's content: a string, or the text blocks of an
/// array of blocks.
fn content_text(content: &serde_json::Value) -> Option<String> {
    match content {
        serde_json::Value::String(text) => Some(text.clone()),
        serde_json::Value::Array(blocks) => {
            let text: Vec<&str> = blocks
                .iter()
                .filter(|block| block.get("type").and_then(|kind| kind.as_str()) == Some("text"))
                .filter_map(|block| block.get("text").and_then(|text| text.as_str()))
                .collect();
            (!text.is_empty()).then(|| text.join("\n"))
        }
        _ => None,
    }
}

fn parse_time(stamp: &str) -> Option<SystemTime> {
    chrono::DateTime::parse_from_rfc3339(stamp)
        .ok()
        .and_then(|time| u64::try_from(time.timestamp_millis()).ok())
        .map(from_millis)
}

/// The session id in a pi session file's name, `<time>_<id>.jsonl`. The
/// time has no `_`, the id can.
pub fn id_from_file_name(path: &str) -> Option<String> {
    let name = Path::new(path).file_stem()?.to_str()?;
    Some(name.split_once('_').map_or(name, |(_, id)| id).to_string())
}

/// Whether a line of a session file is one [`SessionReader`] needs, told
/// before parsing it, as tool results make most of a session's bytes.
fn wanted_line(line: &[u8]) -> bool {
    const MARKERS: [&[u8]; 3] = [
        b"\"type\":\"session_info\"",
        b"\"type\":\"model_change\"",
        b"\"role\":\"user\"",
    ];
    MARKERS
        .iter()
        .any(|marker| line.windows(marker.len()).any(|window| window == *marker))
}

/// What a session file told so far, kept so that a file pi appends to is
/// read from where the last read ended.
#[derive(Clone, Debug, Default)]
pub struct SessionReader {
    header: Option<(String, PathBuf, Option<SystemTime>, Option<String>)>,
    name: Option<String>,
    prompts: Vec<String>,
    model: Option<String>,
    last: Option<SystemTime>,
    /// Bytes read up to the last full line.
    offset: u64,
}

impl SessionReader {
    /// Reads the lines in `bytes`, which start at [`Self::offset`]; a line
    /// without its end yet is left for the next read.
    pub fn read(&mut self, bytes: &[u8]) {
        let complete = bytes
            .iter()
            .rposition(|byte| *byte == b'\n')
            .map_or(0, |end| end + 1);
        for line in bytes[..complete].split(|byte| *byte == b'\n') {
            if line.is_empty() {
                continue;
            }
            if self.header.is_none() {
                // The first line, or nothing of this file counts.
                let Ok(header) = serde_json::from_slice::<Header>(line) else {
                    self.offset = u64::MAX;
                    return;
                };
                if header.kind != "session" {
                    self.offset = u64::MAX;
                    return;
                }
                let created = header.timestamp.as_deref().and_then(parse_time);
                let forked_from = header.parent_session.as_deref().and_then(id_from_file_name);
                self.header = Some((header.id, PathBuf::from(header.cwd), created, forked_from));
                continue;
            }
            if !wanted_line(line) {
                continue;
            }
            let Ok(entry) = serde_json::from_slice::<Entry>(line) else {
                continue;
            };
            if let Some(time) = entry.timestamp.as_deref().and_then(parse_time) {
                self.last = Some(self.last.map_or(time, |last| last.max(time)));
            }
            match entry.kind.as_str() {
                "session_info" => self.name = entry.name.filter(|name| !name.trim().is_empty()),
                "model_change" => self.model = entry.model_id.or(self.model.take()),
                "message" => {
                    if let Some(message) = entry.message
                        && message.role == "user"
                        && let Some(text) = message.content.as_ref().and_then(content_text)
                    {
                        self.prompts.push(text);
                    }
                }
                _ => {}
            }
        }
        self.offset += complete as u64;
    }

    /// The session so far. `modified` is the file's modification time, as
    /// pi writes no time on most lines this reads.
    pub fn session(
        &self,
        path: Option<PathBuf>,
        modified: SystemTime,
        host: Option<&str>,
    ) -> Option<ClaudeSession> {
        let (id, cwd, created, forked_from) = self.header.clone()?;
        let created = created.unwrap_or(modified);
        let title = self
            .name
            .clone()
            .or_else(|| self.prompts.first().cloned())
            .unwrap_or_default();
        Some(ClaudeSession {
            id,
            cwd,
            title: one_line_title(&title),
            created,
            modified: self.last.unwrap_or(created).max(modified).max(created),
            git_branch: None,
            forked: forked_from.is_some(),
            forked_from,
            stats: SessionStats {
                turns: self.prompts.len(),
                model: self.model.clone(),
                last_prompt: self.prompts.last().map(|prompt| one_line_title(prompt)),
                prompts: self
                    .prompts
                    .iter()
                    .rev()
                    .take(crate::MAX_PROMPTS)
                    .rev()
                    .map(|prompt| one_line_title(prompt))
                    .collect::<Vec<_>>()
                    .into(),
                search_text: self
                    .prompts
                    .iter()
                    .map(|prompt| one_line_title(prompt))
                    .collect::<Vec<_>>()
                    .join("\n")
                    .into(),
                read: true,
                ..SessionStats::default()
            },
            path,
            host: host.map(str::to_string),
            agent: Agent::Pi,
        })
    }
}

/// A pi session from the bytes of a whole session file.
pub fn parse_session(
    bytes: &[u8],
    path: Option<PathBuf>,
    modified: SystemTime,
    host: Option<&str>,
) -> Option<ClaudeSession> {
    let mut reader = SessionReader::default();
    if bytes.ends_with(b"\n") {
        reader.read(bytes);
    } else {
        // A file handed over whole ends with its last line.
        let mut whole = bytes.to_vec();
        whole.push(b'\n');
        reader.read(&whole);
    }
    reader.session(path, modified, host)
}

/// What a scan of pi's session files keeps, so that a file is read from
/// where the last scan ended.
#[derive(Default)]
pub struct ScanCache {
    files: HashMap<PathBuf, (u64, SessionReader)>,
}

/// The session files in `dir`, as `--<folder>--/<file>.jsonl` in the
/// default folder and `<file>.jsonl` in one you chose.
fn session_files(dir: &SessionDir) -> Vec<PathBuf> {
    let folders = if dir.by_folder {
        read_dir(&dir.path)
    } else {
        vec![dir.path.clone()]
    };
    folders
        .iter()
        .flat_map(|folder| read_dir(folder))
        .filter(|file| {
            file.extension()
                .is_some_and(|extension| extension == "jsonl")
        })
        .collect()
}

fn read_from(file: &Path, offset: u64) -> std::io::Result<Vec<u8>> {
    let mut opened = std::fs::File::open(file)?;
    opened.seek(SeekFrom::Start(offset))?;
    let mut bytes = Vec::new();
    opened.read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// The pi sessions on this machine, and the pis that run. `alive` tells
/// whether a running file's process still runs; the files of those that
/// don't, left by a pi killed outright, are removed with their inbox.
pub fn scan_local(
    agent_dir: &Path,
    dir: &SessionDir,
    cache: &mut ScanCache,
    alive: impl Fn(u32, Option<SystemTime>) -> bool,
) -> (Vec<ClaudeSession>, HashMap<String, LiveSession>) {
    let mut lines = String::new();
    let running_dir = agent_dir.join("zed").join("running");
    for file in read_dir(&running_dir) {
        if file.extension().is_none_or(|extension| extension != "json") {
            continue;
        }
        if let Ok(text) = std::fs::read_to_string(&file) {
            lines.push_str(text.trim());
            lines.push('\n');
        }
    }
    let mut live = HashMap::default();
    for (id, session) in parse_running(&lines, None) {
        if alive(session.pid, session.started_at) {
            live.insert(id, session);
        } else {
            let pid = session.pid.to_string();
            std::fs::remove_file(running_dir.join(format!("{pid}.json"))).ok();
            std::fs::remove_dir_all(agent_dir.join("zed").join("inbox").join(&pid)).ok();
        }
    }

    let mut files = session_files(dir);
    // A pi started with `--session-dir` keeps its file elsewhere.
    for session in live.values() {
        if let Some(file) = session
            .reported
            .as_ref()
            .and_then(|reported| reported.session_file.clone())
            && !files.contains(&file)
        {
            files.push(file);
        }
    }
    let mut sessions = Vec::new();
    for file in &files {
        let Ok(metadata) = std::fs::metadata(file) else {
            continue;
        };
        let modified = metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        let size = metadata.len();
        let (known_size, reader) = cache.files.entry(file.clone()).or_default();
        if size < *known_size {
            // A file that got shorter was written anew.
            *reader = SessionReader::default();
        }
        if size != *known_size && reader.offset != u64::MAX {
            if let Some(bytes) = read_from(file, reader.offset).log_err() {
                reader.read(&bytes);
            }
        }
        *known_size = size;
        sessions.extend(reader.session(Some(file.clone()), modified, None));
    }
    cache.files.retain(|file, _| files.contains(file));
    (sessions, live)
}

fn read_dir(dir: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(dir)
        .map(|entries| entries.flatten().map(|entry| entry.path()).collect())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    const SESSION: &str = r#"{"type":"session","version":3,"id":"01a1aaaa-0000-7000-8000-0000000000f1","timestamp":"2026-11-05T06:51:19.698Z","cwd":"/home/u/app","parentSession":"/home/u/.pi/agent/sessions/--home-u-app--/2026-11-05T06-50-27-393Z_01a1aaaa-0000-7000-8000-000000000001.jsonl"}
{"type":"model_change","id":"6f415e1c","parentId":null,"timestamp":"2026-11-05T06:51:19.737Z","provider":"fake","modelId":"claude-haiku-5-5"}
{"type":"message","id":"0b7910d5","parentId":"6f415e1c","timestamp":"2026-11-05T06:51:19.743Z","message":{"role":"system","content":""}}
{"type":"message","id":"dd163875","parentId":"0b7910d5","timestamp":"2026-11-05T06:51:20.444Z","message":{"role":"user","content":[{"type":"text","text":"say only F0"}]}}
{"type":"message","id":"e5a23854","parentId":"dd163875","timestamp":"2026-11-05T06:51:21.475Z","message":{"role":"assistant","content":[{"type":"text","text":"F0"}]}}
{"type":"message","id":"e5a23855","parentId":"e5a23854","timestamp":"2026-11-05T06:52:00.000Z","message":{"role":"user","content":"and then\nsay only F1"}}
"#;

    #[test]
    fn a_session_file_gives_its_session() {
        let session = parse_session(
            SESSION.as_bytes(),
            None,
            SystemTime::UNIX_EPOCH,
            Some("devbox"),
        )
        .unwrap();
        assert_eq!(session.id, "01a1aaaa-0000-7000-8000-0000000000f1");
        assert_eq!(session.agent, Agent::Pi);
        assert_eq!(session.cwd, PathBuf::from("/home/u/app"));
        assert_eq!(session.title, "say only F0");
        assert_eq!(session.stats.turns, 2);
        assert_eq!(
            session.stats.last_prompt.as_deref(),
            Some("and then say only F1")
        );
        assert_eq!(session.stats.model.as_deref(), Some("claude-haiku-5-5"));
        assert_eq!(
            session.forked_from.as_deref(),
            Some("01a1aaaa-0000-7000-8000-000000000001")
        );
        assert!(session.modified > session.created);
        assert_eq!(session.host.as_deref(), Some("devbox"));

        let named = format!(
            "{SESSION}{}\n",
            r#"{"type":"session_info","id":"k1","parentId":"e5a23855","timestamp":"2026-11-05T06:53:00.000Z","name":"Release notes"}"#
        );
        let session = parse_session(named.as_bytes(), None, SystemTime::UNIX_EPOCH, None).unwrap();
        assert_eq!(session.title, "Release notes");
        assert!(parse_session(b"not json\n", None, SystemTime::UNIX_EPOCH, None).is_none());
    }

    #[test]
    fn a_session_read_in_pieces_is_the_same_as_read_whole() {
        let whole = parse_session(SESSION.as_bytes(), None, SystemTime::UNIX_EPOCH, None).unwrap();
        let mut reader = SessionReader::default();
        let bytes = SESSION.as_bytes();
        // Cut in the middle of a line: the rest of it comes with the next read.
        let cut = SESSION.find("say only F0").unwrap();
        reader.read(&bytes[..cut]);
        let offset = reader.offset as usize;
        reader.read(&bytes[offset..]);
        let pieces = reader.session(None, SystemTime::UNIX_EPOCH, None).unwrap();
        assert_eq!(pieces, whole);
    }

    #[test]
    fn folders_and_ids_are_named_as_pi_names_them() {
        assert_eq!(
            session_folder_name("/home/ubuntu/.pi/agent"),
            "--home-ubuntu-.pi-agent--"
        );
        assert_eq!(
            session_folder_name("/home/ubuntu/Dev/python/tmp"),
            "--home-ubuntu-Dev-python-tmp--"
        );
        assert_eq!(session_folder_name("C:\\Users\\me"), "--C--Users-me--");
        assert_eq!(
            id_from_file_name("/s/2026-11-05T06-51-19-698Z_my_task.jsonl").as_deref(),
            Some("my_task")
        );
        assert!(valid_id("01a1aaaa-0000-7000-8000-0000000000f1"));
        assert!(valid_id("my_task.2"));
        assert!(!valid_id("-x"));
        assert!(!valid_id("a b"));
        assert!(!valid_id("a;rm"));
        assert!(!valid_id("$(x)"));
        assert!(!valid_id(""));
    }

    #[test]
    fn running_files_become_live_sessions() {
        let lines = concat!(
            r#"{"format":1,"version":"1.5.0","pid":42,"sessionId":"s1","cwd":"/home/u/app","state":"working","stateSince":1000,"keep":"pi-k1","model":"fake/m","models":["fake/m","fake/n"],"commands":[{"name":"compact","description":"Compact","source":"zed"}],"context":{"tokens":1200,"contextWindow":200000,"percent":0.6}}"#,
            "\n",
            r#"{"format":1,"pid":43,"sessionId":"s2","cwd":"/home/u/app","state":"error","detail":"rate limited","stateSince":2000}"#,
            "\n",
            r#"{"format":1,"pid":44,"sessionId":"s2","cwd":"/home/u/app","state":"idle","stateSince":1500}"#,
            "\n",
            r#"{"format":1,"pid":45,"sessionId":"s3","cwd":"/home/u/app","state":"blocked","stateSince":1500}"#,
            "\nnot json\n"
        );
        let live = parse_running(lines, Some("devbox"));
        assert_eq!(live.len(), 3);
        let working = &live["s1"];
        assert_eq!(working.status, LiveStatus::Working);
        assert_eq!(working.agent, Agent::Pi);
        assert!(working.background);
        assert_eq!(working.job_id, "pi-k1");
        assert_eq!(working.version.as_deref(), Some("1.5.0"));
        assert_eq!(working.host.as_deref(), Some("devbox"));
        let reported = working.reported.as_ref().unwrap();
        assert_eq!(reported.models, ["fake/m", "fake/n"]);
        assert_eq!(reported.commands[0].source, "zed");
        assert_eq!(reported.context_window, Some(200000));
        let failed = &live["s2"];
        assert_eq!(failed.pid, 43, "the newer file wins");
        assert!(!failed.background);
        assert_eq!(failed.job_id, "");
        let job = failed.job.as_ref().unwrap();
        assert_eq!(job.state.as_deref(), Some("failed"));
        assert_eq!(job.tempo.as_deref(), Some("idle"));
        assert_eq!(job.detail.as_deref(), Some("rate limited"));
        let blocked = &live["s3"];
        assert_eq!(blocked.status, LiveStatus::NeedsInput);
        let job = blocked.job.as_ref().unwrap();
        assert_eq!(job.tempo.as_deref(), Some("blocked"));
        assert_eq!(job.needs.as_deref(), Some("pi is waiting for your answer"));
    }

    #[test]
    fn session_folders_follow_pis_settings() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            session_dir(dir.path(), None),
            SessionDir {
                path: dir.path().join("sessions"),
                by_folder: true
            }
        );
        std::fs::write(
            dir.path().join("settings.json"),
            r#"{"sessionDir":"/data/pi"}"#,
        )
        .unwrap();
        assert_eq!(
            session_dir(dir.path(), None).path,
            PathBuf::from("/data/pi")
        );
        assert!(!session_dir(dir.path(), None).by_folder);
        assert_eq!(
            session_dir(dir.path(), Some(PathBuf::from("/env/pi"))).path,
            PathBuf::from("/env/pi")
        );
        std::fs::write(dir.path().join("settings.json"), r#"{"sessionDir":"rel"}"#).unwrap();
        assert!(session_dir(dir.path(), None).by_folder);
    }

    #[test]
    fn a_local_scan_reads_what_was_added() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("sessions").join("--home-u-app--");
        std::fs::create_dir_all(&folder).unwrap();
        let file =
            folder.join("2026-11-05T06-51-19-698Z_01a1aaaa-0000-7000-8000-0000000000f1.jsonl");
        std::fs::write(&file, SESSION).unwrap();
        let running = dir.path().join("zed").join("running");
        std::fs::create_dir_all(&running).unwrap();
        std::fs::write(
            running.join("7.json"),
            r#"{"format":1,"pid":7,"sessionId":"01a1aaaa-0000-7000-8000-0000000000f1","cwd":"/home/u/app","state":"idle"}"#,
        )
        .unwrap();
        std::fs::write(running.join("7.json.tmp"), "half").unwrap();
        std::fs::write(
            running.join("8.json"),
            r#"{"format":1,"pid":8,"sessionId":"gone","cwd":"/home/u/app","state":"idle"}"#,
        )
        .unwrap();
        let inbox = dir.path().join("zed").join("inbox").join("8");
        std::fs::create_dir_all(&inbox).unwrap();
        let session_dir = session_dir(dir.path(), None);
        let mut cache = ScanCache::default();
        let (sessions, live) = scan_local(dir.path(), &session_dir, &mut cache, |pid, _| pid == 7);
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].path.as_deref(), Some(file.as_path()));
        assert_eq!(sessions[0].stats.turns, 2);
        assert_eq!(
            live.keys().collect::<Vec<_>>(),
            ["01a1aaaa-0000-7000-8000-0000000000f1"]
        );
        assert!(!running.join("8.json").exists(), "a dead pi's file goes");
        assert!(!inbox.exists(), "and its inbox");

        let mut appended = std::fs::OpenOptions::new()
            .append(true)
            .open(&file)
            .unwrap();
        std::io::Write::write_all(
            &mut appended,
            br#"{"type":"message","id":"x","parentId":"e5a23855","timestamp":"2026-11-05T06:59:00.000Z","message":{"role":"user","content":"third"}}
"#,
        )
        .unwrap();
        let (again, _) = scan_local(dir.path(), &session_dir, &mut cache, |_, _| false);
        assert_eq!(again[0].stats.turns, 3);
        assert_eq!(again[0].stats.last_prompt.as_deref(), Some("third"));
    }
}
