//! `zed-term turn`: how the turns of a plain Claude stand, for the sidebar.
//! Claude Code tells that itself only for its background sessions, in
//! their job files; a plain Claude runs the sidebar's hooks, `zed-term turn
//! prompt|stop|fail`, which write a file of the same fields for each
//! session, `~/.cache/zed-claude/turns/<session id>`: that a turn runs,
//! that it ended, or that an error of the API ended it, and the permission
//! mode it had.
//!
//! Until 2026-11-26 the Stop hook also had a small model read the end of
//! Claude's last message, to tell a turn that waits for its owner's reply
//! from one that is done, as Claude Code does for a background session.
//! The owner had it removed ("just remove this", on learning that a model
//! judged it): a turn that ends with a message is done.

use crate::claude::write_whole;
use crate::files::{private_folder, valid_id};
use anyhow::{Context as _, Result};
use serde_json::{Map, Value};
use std::fs::{self, File};
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// The most characters of an error the sidebar gets.
const TEXT_LIMIT: usize = 300;
const LOG_LIMIT: u64 = 1 << 20;
/// Results older than this go.
const RESULTS_STAY: Duration = Duration::from_secs(30 * 24 * 3600);
const LOG_NAME: &str = "turn.log";

/// How a turn stands, as the session's file says it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Turn {
    /// `working`, `done` or `failed`.
    state: String,
    /// `active` while the turn runs, `idle` once it ended.
    tempo: String,
    /// The error a failed turn ended with.
    detail: String,
    /// The permission mode the hook's input named.
    mode: String,
}

impl Turn {
    fn new(state: &str, tempo: &str, mode: &str) -> Turn {
        Turn {
            state: state.into(),
            tempo: tempo.into(),
            mode: mode.into(),
            ..Turn::default()
        }
    }

    /// The fields Claude Code's job files have, and the mode.
    fn json(&self, now: SystemTime) -> String {
        let mut fields = Map::new();
        let mut put = |key: &str, value: &str, always: bool| {
            if always || !value.is_empty() {
                fields.insert(key.to_string(), Value::String(value.to_string()));
            }
        };
        put("state", &self.state, true);
        put("tempo", &self.tempo, true);
        put("detail", &self.detail, false);
        put("updatedAt", &utc_text(now), true);
        put("mode", &self.mode, false);
        Value::Object(fields).to_string()
    }
}

/// `2026-11-25T14:18:29.123Z`, as Claude Code writes times.
fn utc_text(time: SystemTime) -> String {
    let since = time
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default();
    let seconds = since.as_secs();
    // Days to a date, after Howard Hinnant's `civil_from_days`.
    let days = (seconds / 86400) as i64 + 719_468;
    let era = days.div_euclid(146_097);
    let day_of_era = days.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * shifted_month + 2) / 5 + 1;
    let month = if shifted_month < 10 {
        shifted_month + 3
    } else {
        shifted_month - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        seconds % 86400 / 3600,
        seconds % 3600 / 60,
        seconds % 60,
        since.subsec_millis()
    )
}

/// The folder of the sessions' files, private to this user.
fn turns_folder() -> Result<PathBuf> {
    let home = std::env::var_os("HOME").context("HOME isn't set")?;
    let folder = PathBuf::from(home)
        .join(".cache")
        .join("zed-claude")
        .join("turns");
    private_folder(&folder)?;
    Ok(folder)
}

/// What the hook `event` does with its `input`: writes how the turn of
/// the session stands.
fn record(folder: &Path, event: &str, input: &str) -> Result<()> {
    let input: Value = serde_json::from_str(input).context("reading the hook's input")?;
    let text = |key: &str| input.get(key).and_then(Value::as_str);
    let session = text("session_id")
        .filter(|session| valid_id(session))
        .context("the hook's input names no session")?;
    // The launcher takes the mode from the file into a command line.
    let mode = text("permission_mode")
        .filter(|mode| mode.chars().all(|character| character.is_ascii_alphanumeric()))
        .unwrap_or_default();
    let turn = match event {
        "prompt" => Turn::new("working", "active", mode),
        "stop" => Turn::new("done", "idle", mode),
        "fail" => Turn {
            detail: shown(
                ["error", "message", "reason"]
                    .into_iter()
                    .find_map(text)
                    .unwrap_or("API error"),
            ),
            ..Turn::new("failed", "idle", mode)
        },
        other => anyhow::bail!("no hook {other:?}"),
    };
    write_whole(&folder.join(session), &turn.json(SystemTime::now()))
}

/// `zed-term turn <event>`: a hook of Claude Code, with the hook's input on
/// stdin. What a hook prints and how it ends mean something to Claude Code,
/// so this prints nothing and the program ends with 0 whatever happens;
/// what goes wrong is in `turn.log`.
pub fn hook(event: &str) {
    std::panic::set_hook(Box::new(|_| {}));
    let Ok(folder) = turns_folder() else {
        return;
    };
    let done = std::panic::catch_unwind(|| {
        let mut input = String::new();
        std::io::stdin()
            .read_to_string(&mut input)
            .context("reading the hook's input")?;
        record(&folder, event, &input)?;
        if event == "stop" {
            remove_old(&folder);
        }
        anyhow::Ok(())
    });
    match done {
        Ok(Ok(())) => {}
        Ok(Err(error)) => log(&folder, &format!("turn {event}: {error:#}")),
        Err(_) => log(&folder, &format!("turn {event} failed")),
    }
}

/// `text` as a line the sidebar shows: without control characters, and
/// `TEXT_LIMIT` characters at most.
fn shown(text: &str) -> String {
    text.trim()
        .chars()
        .map(|character| if character.is_whitespace() { ' ' } else { character })
        .filter(|character| !character.is_control())
        .take(TEXT_LIMIT)
        .collect()
}

/// Adds a line to `turn.log`.
fn log(folder: &Path, line: &str) {
    log_to(&folder.join(LOG_NAME), line);
}

/// Adds a line to the log at `path`, which keeps its newer half once it is
/// `LOG_LIMIT` long. Nothing else can say that this failed.
pub fn log_to(path: &Path, line: &str) {
    if fs::metadata(path).is_ok_and(|log| log.len() > LOG_LIMIT)
        && let Ok(text) = fs::read(path)
    {
        let half = text.len() / 2;
        let start = text
            .iter()
            .skip(half)
            .position(|byte| *byte == b'\n')
            .map_or(half, |offset| half + offset + 1);
        fs::write(path, text.get(start..).unwrap_or_default()).ok();
    }
    let line = format!(
        "{} {}: {}\n",
        utc_text(SystemTime::now()),
        std::process::id(),
        line.replace('\n', " ")
    );
    File::options()
        .create(true)
        .append(true)
        .open(path)
        .and_then(|mut file| file.write_all(line.as_bytes()))
        .ok();
}

/// Removes the files of sessions whose last turn is `RESULTS_STAY` ago,
/// and what a version with the judge left of them (locks, messages, its
/// log).
fn remove_old(folder: &Path) {
    let Ok(files) = fs::read_dir(folder) else {
        return;
    };
    for file in files.flatten() {
        let old = file
            .metadata()
            .and_then(|metadata| metadata.modified())
            .ok()
            .and_then(|modified| modified.elapsed().ok())
            .is_some_and(|age| age > RESULTS_STAY);
        if old
            && file.file_name() != LOG_NAME
            && let Err(error) = fs::remove_file(file.path())
        {
            log(folder, &format!("removing {}: {error}", file.path().display()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SESSION: &str = "0b4f9c1e-2d7a-4e7b-9c3a-6f1d2e3a4b5c";

    fn test_folder(name: &str) -> PathBuf {
        let folder =
            std::env::temp_dir().join(format!("zed-term-test-{}-turn-{name}", std::process::id()));
        fs::create_dir_all(&folder).unwrap();
        folder
    }

    fn written(folder: &Path) -> Value {
        serde_json::from_str(&fs::read_to_string(folder.join(SESSION)).unwrap()).unwrap()
    }

    fn input(more: &str) -> String {
        format!(
            r#"{{"session_id":"{SESSION}","prompt_id":"p1","permission_mode":"plan","hook_event_name":"X"{more}}}"#
        )
    }

    #[test]
    fn times_are_written_as_claude_code_writes_them() {
        let at = |seconds: u64, millis: u32| {
            utc_text(SystemTime::UNIX_EPOCH + Duration::new(seconds, millis * 1_000_000))
        };
        assert_eq!(at(0, 0), "1970-01-01T00:00:00.000Z");
        assert_eq!(at(1_795_616_309, 123), "2026-11-25T14:18:29.123Z");
        // A leap day, and the days around the turn of a year.
        assert_eq!(at(1_709_208_000, 0), "2024-02-29T12:00:00.000Z");
        assert_eq!(at(1_767_225_599, 999), "2025-12-31T23:59:59.999Z");
        assert_eq!(at(1_767_225_600, 0), "2026-01-01T00:00:00.000Z");
    }

    #[test]
    fn the_hooks_write_how_the_turn_stands() {
        let folder = test_folder("hooks");
        // A message was sent: the turn runs.
        record(&folder, "prompt", &input("")).unwrap();
        let running = written(&folder);
        assert_eq!(running["state"], "working");
        assert_eq!(running["tempo"], "active");
        assert_eq!(running["mode"], "plan");
        assert!(running.get("needs").is_none() && running.get("detail").is_none());
        let stamp = running["updatedAt"].as_str().unwrap();
        assert!(stamp.len() == 24 && stamp.ends_with('Z'), "{stamp}");

        // It ended: done, whatever Claude's last message says, also a
        // question. Nothing reads the message.
        let stop = input(r#","last_assistant_message":"Shall I go on?","stop_hook_active":false"#);
        record(&folder, "stop", &stop).unwrap();
        let done = written(&folder);
        assert_eq!((done["state"].as_str(), done["tempo"].as_str()), (Some("done"), Some("idle")));
        assert_eq!(done["mode"], "plan");
        assert!(done.get("needs").is_none() && done.get("detail").is_none());
        let files: Vec<_> = fs::read_dir(&folder).unwrap().flatten().collect();
        assert_eq!(files.len(), 1, "{files:?}");
        record(&folder, "stop", &input("")).unwrap();

        // An error of the API ended it.
        let failed = input(r#","error":{"type":"x"},"message":"Overloaded\nagain""#);
        record(&folder, "fail", &failed).unwrap();
        let failed = written(&folder);
        assert_eq!(failed["state"], "failed");
        assert_eq!(failed["tempo"], "idle");
        assert_eq!(failed["detail"], "Overloaded again");
        record(&folder, "fail", &input("")).unwrap();
        assert_eq!(written(&folder)["detail"], "API error");
        let long = input(&format!(r#","message":"{}""#, "é".repeat(400)));
        record(&folder, "fail", &long).unwrap();
        assert_eq!(written(&folder)["detail"].as_str().unwrap().chars().count(), TEXT_LIMIT);

        // What isn't a hook's input, or names no session, writes nothing.
        fs::remove_file(folder.join(SESSION)).unwrap();
        assert!(record(&folder, "prompt", "not json").is_err());
        assert!(record(&folder, "prompt", r#"{"session_id":"../x"}"#).is_err());
        assert!(record(&folder, "other", &input("")).is_err());
        assert!(!folder.join(SESSION).exists());
        fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn old_results_go_and_the_log_stays_short() {
        let folder = test_folder("old");
        let age = |name: &str, days: u64| {
            let path = folder.join(name);
            fs::write(&path, "{}").unwrap();
            let file = File::options().write(true).open(&path).unwrap();
            file.set_modified(SystemTime::now() - Duration::from_secs(days * 24 * 3600))
                .unwrap();
        };
        age("old-session", 31);
        // What a version with the judge left.
        age("old-session.lock", 400);
        age("old-session.token.in", 31);
        age("judge.log", 31);
        age("new-session", 29);
        age(LOG_NAME, 31);
        remove_old(&folder);
        let mut left: Vec<String> = fs::read_dir(&folder)
            .unwrap()
            .map(|file| file.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        assert_eq!(left, ["new-session", LOG_NAME]);

        let line = "x".repeat(1000);
        for _ in 0..1200 {
            log(&folder, &line);
        }
        let length = fs::metadata(folder.join(LOG_NAME)).unwrap().len();
        assert!(length > LOG_LIMIT / 2 && length <= LOG_LIMIT + 2000, "{length}");
        let text = fs::read_to_string(folder.join(LOG_NAME)).unwrap();
        assert!(text.lines().all(|line| line.ends_with(&"x".repeat(1000))));
        fs::remove_dir_all(folder).unwrap();
    }
}
