//! A record of what you do in the sidebar and in a session's message box,
//! and of what the sidebar shows by itself: one JSON object a line, a file
//! a month, in `claude-sidebar-usage` under Zed's data folder. It stays on
//! this machine. It tells which buttons, menu entries and keys are in use,
//! and, from the times of an action and of the event that shows its result,
//! how long the sidebar took.

use serde_json::{Map, Value};
use std::sync::OnceLock;

/// How an action reached the sidebar.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Via {
    /// A click on a row or on a button.
    Pointer,
    /// An entry of a right-click menu.
    Menu,
    Key,
    /// `zed claude` in a terminal.
    Command,
    Drag,
    /// The pop-up of a session that needs you.
    PopUp,
}

impl Via {
    fn name(self) -> &'static str {
        match self {
            Via::Pointer => "pointer",
            Via::Menu => "menu",
            Via::Key => "key",
            Via::Command => "command",
            Via::Drag => "drag",
            Via::PopUp => "pop-up",
        }
    }
}

/// Something you did. `fields` is a JSON object with what it was done to.
pub(crate) fn action(name: &str, via: Via, fields: Value) {
    if via == Via::Menu {
        MENU_PICKS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
    write("action", name, Some(via), fields);
}

static MENU_PICKS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// How many menu entries were picked so far, for a menu to tell when it
/// closes whether one of its entries was.
pub(crate) fn menu_picks() -> usize {
    MENU_PICKS.load(std::sync::atomic::Ordering::Relaxed)
}

/// Something the sidebar showed or did by itself.
pub(crate) fn event(name: &str, fields: Value) {
    write("event", name, None, fields);
}

fn write(kind: &str, name: &str, via: Option<Via>, fields: Value) {
    let mut line = Map::new();
    line.insert(
        "time".into(),
        chrono::Local::now()
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, false)
            .into(),
    );
    line.insert("kind".into(), kind.into());
    line.insert("name".into(), name.into());
    if let Some(via) = via {
        line.insert("via".into(), via.name().into());
    }
    if let Value::Object(fields) = fields {
        line.extend(fields);
    }
    #[cfg(test)]
    RECORDED.with_borrow_mut(|recorded| recorded.push(Value::Object(line)));
    #[cfg(not(test))]
    if let Some(writer) = WRITER.get_or_init(start_writer) {
        // The writer only ends with Zed.
        writer.send(line).ok();
    }
}

#[cfg(test)]
thread_local! {
    static RECORDED: std::cell::RefCell<Vec<Value>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// What the test on this thread recorded since it last asked.
#[cfg(test)]
pub(crate) fn take() -> Vec<Value> {
    RECORDED.with_borrow_mut(std::mem::take)
}

#[cfg_attr(test, allow(dead_code))]
static WRITER: OnceLock<Option<std::sync::mpsc::Sender<Map<String, Value>>>> = OnceLock::new();

/// A thread that appends the lines, so that no click waits for the disk.
/// Each line also says which machine and which build wrote it, as the
/// files of several machines are read together.
#[cfg_attr(test, allow(dead_code))]
fn start_writer() -> Option<std::sync::mpsc::Sender<Map<String, Value>>> {
    use std::io::Write as _;

    let (sender, receiver) = std::sync::mpsc::channel::<Map<String, Value>>();
    let folder = paths::data_dir().join("claude-sidebar-usage");
    std::thread::Builder::new()
        .name("claude-sidebar-usage".into())
        .spawn(move || {
            let machine = smol::block_on(smol::process::Command::new("hostname").output())
                .ok()
                .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_string())
                .unwrap_or_default();
            // The fork has no version numbers of its own; the time its
            // binary was written tells the builds apart.
            let build = std::env::current_exe()
                .and_then(std::fs::metadata)
                .and_then(|metadata| metadata.modified())
                .ok()
                .map(|modified| {
                    chrono::DateTime::<chrono::Local>::from(modified)
                        .format("%Y-%m-%dT%H:%M")
                        .to_string()
                })
                .unwrap_or_default();
            let pid = std::process::id();
            if let Err(error) = std::fs::create_dir_all(&folder) {
                log::warn!("claude sidebar can't keep its usage record in {folder:?}: {error}");
                return;
            }
            let mut failed = false;
            for mut line in receiver {
                line.insert("machine".into(), machine.clone().into());
                line.insert("build".into(), build.clone().into());
                line.insert("pid".into(), pid.into());
                let month = chrono::Local::now().format("%Y-%m").to_string();
                let written = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(folder.join(format!("{month}.jsonl")))
                    .and_then(|mut file| {
                        let mut text = Value::Object(line).to_string();
                        text.push('\n');
                        file.write_all(text.as_bytes())
                    });
                match written {
                    Ok(()) => failed = false,
                    // Said once, as every line after it would fail too.
                    Err(error) if !failed => {
                        failed = true;
                        log::warn!("claude sidebar can't write its usage record: {error}");
                    }
                    Err(_) => {}
                }
            }
        })
        .ok()
        .map(|_| sender)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_line_has_its_time_kind_name_and_fields() {
        take();
        action("stop-session", Via::Menu, json!({"session": "abc", "tab": true}));
        event("status", json!({"session": "abc", "to": "idle"}));
        let lines = take();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0]["kind"], "action");
        assert_eq!(lines[0]["name"], "stop-session");
        assert_eq!(lines[0]["via"], "menu");
        assert_eq!(lines[0]["session"], "abc");
        assert_eq!(lines[0]["tab"], true);
        assert!(lines[0]["time"].as_str().is_some_and(|time| time.len() >= 23));
        assert_eq!(lines[1]["kind"], "event");
        assert!(lines[1].get("via").is_none());
        assert!(take().is_empty());
    }
}
