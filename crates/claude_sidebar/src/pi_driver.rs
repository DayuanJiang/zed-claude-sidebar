//! pi in the sidebar: how its tabs are told apart, started and stopped.
//! See `agent_driver.rs`.

use anyhow::{Context as _, Result};
use claude_sessions::{ClaudeSession, LiveSession, pi};
use collections::HashMap;
use gpui::{AsyncApp, WeakEntity};
use parking_lot::Mutex;
use std::{
    path::{Path, PathBuf},
    sync::LazyLock,
    time::{Duration, SystemTime},
};
use terminal::{TaskStatus, Terminal};
use util::ResultExt as _;
use workspace::Workspace;

/// The pi extension, which Zed puts in pi's extensions folder on every
/// machine with pi. Its first line names its version.
pub(crate) const EXTENSION: &str = include_str!("zed-sidebar.ts");

/// Hands `message` to the pi `pid` through its inbox, on the machine of
/// `workspace` or this one, and tells whether pi took it. The extension
/// claims a message within its 300 ms poll; one it doesn't claim within 2
/// seconds is taken back, and one it turns down, as for another session,
/// comes back with why.
pub(crate) async fn deliver(
    workspace: Option<&WeakEntity<Workspace>>,
    pid: u32,
    message: &serde_json::Value,
    cx: &mut AsyncApp,
) -> Result<()> {
    let millis = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let random = uuid::Uuid::new_v4().simple().to_string();
    let name = format!("{millis}-{}", &random[..8]);
    let pid = pid.to_string();
    let json = message.to_string();
    let args = ["-c", DELIVER_SH, "sh", pid.as_str(), name.as_str()];
    let output = match workspace {
        Some(workspace) => crate::remote::run(workspace, "sh", &args, Some(&json), cx).await?,
        None => {
            let args: Vec<String> = args.iter().map(|arg| arg.to_string()).collect();
            cx.background_executor()
                .spawn(async move {
                    use futures::AsyncWriteExt as _;
                    let mut child = util::command::new_command("sh")
                        .args(&args)
                        .stdin(util::command::Stdio::piped())
                        .stdout(util::command::Stdio::piped())
                        .spawn()?;
                    if let Some(mut stdin) = child.stdin.take() {
                        stdin.write_all(json.as_bytes()).await?;
                    }
                    anyhow::Ok(child.output().await?.stdout)
                })
                .await?
        }
    };
    let said = String::from_utf8_lossy(&output);
    match said.lines().map(str::trim).rfind(|line| !line.is_empty()) {
        Some("taken") => Ok(()),
        Some(line) if line.starts_with("failed ") => {
            anyhow::bail!("{}", line.trim_start_matches("failed ").trim())
        }
        other => anyhow::bail!("handing the message to pi printed {other:?}"),
    }
}

/// The inbox message for what the box sends to pi: one of pi's own
/// commands the extension runs (`source` "zed"), or text with its images,
/// which pi reads as typed, commands of extensions, templates and skills
/// included. An extension before version 2 lists pi's commands that need
/// its own screen as `source` "pi", which it can't run.
pub(crate) fn message_for(
    session_id: &str,
    live: &LiveSession,
    text: &str,
) -> Result<serde_json::Value> {
    if let Some(command) = text.trim().strip_prefix('/') {
        let (name, args) = command
            .split_once(char::is_whitespace)
            .unwrap_or((command, ""));
        let known = live
            .reported
            .as_ref()
            .and_then(|reported| reported.commands.iter().find(|known| known.name == name));
        match known.map(|known| known.source.as_str()) {
            Some("zed") => {
                return Ok(serde_json::json!({
                    "sessionId": session_id,
                    "command": name,
                    "args": args.trim(),
                }));
            }
            Some("pi") => anyhow::bail!(
                "type /{name} in pi's own input line, above the box (this pi started with an older extension)"
            ),
            _ => {}
        }
    }
    let (text, images) = split_images(text);
    Ok(serde_json::json!({
        "sessionId": session_id,
        "text": text,
        "images": images,
    }))
}

/// `pid name`, the message on stdin: see [`deliver`].
const DELIVER_SH: &str = r#"dir=${PI_CODING_AGENT_DIR:-$HOME/.pi/agent}
inbox="$dir/zed/inbox/$1"
[ -d "$inbox" ] || { echo "failed pi isn't running"; exit 0; }
file="$inbox/$2.json"
cat > "$inbox/$2.tmp" && mv "$inbox/$2.tmp" "$file" || { echo "failed couldn't write the message"; exit 0; }
tries=0
while [ -f "$file" ] && [ "$tries" -lt 20 ]; do sleep 0.1; tries=$((tries + 1)); done
if [ -f "$file" ] && mv "$file" "$inbox/$2.cancelled" 2> /dev/null; then
  echo "failed pi didn't respond"
  exit 0
fi
tries=0
while [ "$tries" -lt 10 ]; do
  if [ -f "$inbox/$2.failed" ]; then
    printf 'failed '
    sed -n 's/.*"reason":"\([^"]*\)".*/\1/p' "$inbox/$2.failed"
    rm -f "$inbox/$2.failed"
    exit 0
  fi
  [ -f "$inbox/$2.taking" ] || break
  sleep 0.1
  tries=$((tries + 1))
done
echo taken
"#;

/// The image files the box mentions in `text` (`@path` or `@"path"`),
/// which pi takes as images beside the text, and the text without them.
pub(crate) fn split_images(text: &str) -> (String, Vec<String>) {
    const IMAGE_EXTENSIONS: [&str; 5] = ["png", "jpg", "jpeg", "gif", "webp"];
    let is_image = |path: &str| {
        Path::new(path)
            .extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| IMAGE_EXTENSIONS.contains(&extension.to_lowercase().as_str()))
    };
    let mut images = Vec::new();
    let mut kept = String::new();
    let mut rest = text;
    while let Some(at) = rest.find('@') {
        let (before, mention) = rest.split_at(at);
        let mention = &mention[1..];
        let (path, after) = if let Some(quoted) = mention.strip_prefix('"') {
            match quoted.find('"') {
                Some(end) => (&quoted[..end], &quoted[end + 1..]),
                None => ("", mention),
            }
        } else {
            let end = mention.find(char::is_whitespace).unwrap_or(mention.len());
            (&mention[..end], &mention[end..])
        };
        kept.push_str(before);
        if !path.is_empty() && path.starts_with('/') && is_image(path) {
            images.push(path.to_string());
        } else {
            kept.push('@');
            kept.push_str(&mention[..mention.len() - after.len()]);
        }
        rest = after;
    }
    kept.push_str(rest);
    (kept.trim().to_string(), images)
}

/// pi on a machine, as [`detect`] finds it.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Installed {
    pub program: String,
    pub agent_dir: String,
    pub version: Option<String>,
}

/// Finds pi on the host of `workspace` and puts the extension in its
/// extensions folder when it isn't there or is older, in one command. An
/// extension of the same name without the version line is someone else's
/// and stays.
pub(crate) async fn detect(
    workspace: &WeakEntity<Workspace>,
    cx: &mut AsyncApp,
) -> Result<Option<Installed>> {
    let output =
        crate::remote::run(workspace, "sh", &["-c", DETECT_SH], Some(EXTENSION), cx).await?;
    let output = String::from_utf8_lossy(&output);
    let Some(line) = output.lines().map(str::trim).rfind(|line| !line.is_empty()) else {
        anyhow::bail!("looking for pi on the host printed nothing");
    };
    if line == "none" {
        return Ok(None);
    }
    let fields: Vec<&str> = line.split('\t').collect();
    let [kind, program, agent_dir, version, extension] = fields[..] else {
        anyhow::bail!("looking for pi on the host printed {line:?}");
    };
    anyhow::ensure!(kind == "pi", "looking for pi on the host printed {line:?}");
    match extension {
        "written" => log::info!("claude sidebar put its pi extension in {agent_dir}/extensions"),
        "foreign" => log::warn!(
            "{agent_dir}/extensions/zed-sidebar.ts on the host isn't the sidebar's, so pi sessions there don't show what they do"
        ),
        _ => {}
    }
    Ok(Some(Installed {
        program: program.to_string(),
        agent_dir: agent_dir.to_string(),
        version: (!version.is_empty()).then(|| version.to_string()),
    }))
}

/// Prints `none`, or `pi <program> <agent dir> <version> <extension>` with
/// tabs, where the extension was "written", "current" or "foreign". The
/// extension comes on stdin, its version on its first line.
const DETECT_SH: &str = r#"dir=${PI_CODING_AGENT_DIR:-$HOME/.pi/agent}
program=$(command -v pi 2>/dev/null)
for candidate in "$HOME/.pi/agent/bin/pi" "$HOME/bin/pi" "$HOME/.local/bin/pi"; do
  [ -n "$program" ] && break
  [ -x "$candidate" ] && program=$candidate
done
[ -n "$program" ] || { echo none; exit 0; }
version=$(cat "$dir/install/current-version" 2>/dev/null | head -n 1)
marker='// zed-sidebar-extension-version: '
IFS= read -r want
extension="$dir/extensions/zed-sidebar.ts"
have=$(head -n 1 "$extension" 2>/dev/null)
state=current
case $have in
  '') state=written ;;
  "$marker"*) [ "${have#"$marker"}" -lt "${want#"$marker"}" ] 2>/dev/null && state=written ;;
  *) state=foreign ;;
esac
mkdir -p "$dir/zed/running" "$dir/zed/inbox"
if [ "$state" = written ]; then
  mkdir -p "$dir/extensions" &&
    { printf '%s\n' "$want"; cat; } > "$extension.zed-tmp" &&
    mv "$extension.zed-tmp" "$extension" || state=failed
fi
printf 'pi\t%s\t%s\t%s\t%s\n' "$program" "$dir" "$version" "$state"
"#;

/// What runs on the host of `workspace`: the running files of pis that
/// still run. The files of pis that ended without removing theirs, as when
/// killed, go with their inbox.
pub(crate) async fn read_running(
    workspace: &WeakEntity<Workspace>,
    host: &str,
    cx: &mut AsyncApp,
) -> Result<HashMap<String, LiveSession>> {
    let output = crate::remote::run(workspace, "sh", &["-c", RUNNING_SH], None, cx).await?;
    let output = String::from_utf8_lossy(&output);
    anyhow::ensure!(
        output.lines().any(|line| line.trim() == "end"),
        "reading pi's running files on the host printed no end"
    );
    let lines: String = output
        .lines()
        .filter_map(|line| line.strip_prefix("pi\t"))
        .map(|line| format!("{line}\n"))
        .collect();
    Ok(pi::parse_running(&lines, Some(host)))
}

const RUNNING_SH: &str = r#"dir=${PI_CODING_AGENT_DIR:-$HOME/.pi/agent}
for file in "$dir"/zed/running/*.json; do
  [ -f "$file" ] || continue
  pid=${file##*/}
  pid=${pid%.json}
  alive=1
  kill -0 "$pid" 2>/dev/null || alive=
  start=$(sed -n 's/.*"procStart": *"\{0,1\}\([0-9][0-9]*\).*/\1/p' "$file")
  if [ -n "$alive" ] && [ -n "$start" ] && [ -r "/proc/$pid/stat" ] &&
    [ "$(sed 's/.*) //' "/proc/$pid/stat" | cut -d' ' -f20)" != "$start" ]; then
    alive=
  fi
  if [ -z "$alive" ]; then
    rm -f "$file"
    rm -rf "$dir/zed/inbox/$pid"
    continue
  fi
  printf 'pi\t'
  tr -d '\n' < "$file"
  echo
done
echo end
"#;

/// What listing a folder's pi sessions on a host kept, by host and folder:
/// each file's name, size and modification time, and its session, so that
/// only the files that changed come over again.
static LISTED: LazyLock<
    Mutex<HashMap<(String, PathBuf), HashMap<String, (String, Option<ClaudeSession>)>>>,
> = LazyLock::new(Default::default);

/// The pi sessions of the project folder `root` on the host of `workspace`.
pub(crate) async fn list_folder(
    workspace: &WeakEntity<Workspace>,
    host: &str,
    root: &Path,
    cx: &mut AsyncApp,
) -> Result<Vec<ClaudeSession>> {
    let cache_key = (host.to_string(), root.to_path_buf());
    let known: Vec<String> = LISTED
        .lock()
        .get(&cache_key)
        .map(|files| files.values().map(|(key, _)| key.clone()).collect())
        .unwrap_or_default();
    let root_text = root.to_string_lossy();
    let folder = pi::session_folder_name(&root_text);
    // The folder is matched in the first line as JSON writes it.
    let cwd_json = serde_json::to_string(&root_text).unwrap_or_default();
    let known = known.join(" ");
    let output = crate::remote::run(
        workspace,
        "sh",
        &["-c", LIST_SH, "sh", &folder, &known, &cwd_json],
        None,
        cx,
    )
    .await?;
    let output = String::from_utf8_lossy(&output);
    anyhow::ensure!(
        output.lines().any(|line| line.trim() == "end"),
        "listing pi sessions on the host printed no end"
    );
    let mut cache = LISTED.lock();
    let earlier = cache.remove(&cache_key).unwrap_or_default();
    let files = parse_listing(&output, host, &earlier);
    let sessions = files
        .values()
        .filter_map(|(_, session)| session.clone())
        .filter(|session| claude_sessions::project_folder(&session.cwd) == root)
        .collect();
    cache.insert(cache_key, files);
    Ok(sessions)
}

/// The sessions [`list_folder`] found last for `root` on `host`.
pub(crate) fn listed_before(host: &str, root: &Path) -> Vec<ClaudeSession> {
    LISTED
        .lock()
        .get(&(host.to_string(), root.to_path_buf()))
        .map(|files| {
            files
                .values()
                .filter_map(|(_, session)| session.clone())
                .filter(|session| claude_sessions::project_folder(&session.cwd) == root)
                .collect()
        })
        .unwrap_or_default()
}

type ListedFiles = HashMap<String, (String, Option<ClaudeSession>)>;

/// The files [`LIST_SH`] printed, with their sessions: read from the lines
/// it printed, or the ones in `earlier` for files that didn't change.
fn parse_listing(output: &str, host: &str, earlier: &ListedFiles) -> ListedFiles {
    let mut files = ListedFiles::default();
    let mut current: Option<(String, String, pi::SessionReader)> = None;
    let finish = |current: Option<(String, String, pi::SessionReader)>, files: &mut ListedFiles| {
        let Some((path, key, reader)) = current else {
            return;
        };
        let modified = key
            .rsplit(':')
            .next()
            .and_then(|seconds| seconds.parse::<u64>().ok())
            .map_or(SystemTime::UNIX_EPOCH, |seconds| {
                SystemTime::UNIX_EPOCH + Duration::from_secs(seconds)
            });
        let session = reader.session(Some(PathBuf::from(&path)), modified, Some(host));
        files.insert(path, (key, session));
    };
    for line in output.lines() {
        if let Some(rest) = line.strip_prefix("file\t") {
            finish(current.take(), &mut files);
            let Some((path, key)) = rest.split_once('\t') else {
                continue;
            };
            match earlier.get(path).filter(|(known_key, _)| known_key == key) {
                Some(known) => {
                    files.insert(path.to_string(), known.clone());
                }
                None => {
                    current = Some((
                        path.to_string(),
                        key.to_string(),
                        pi::SessionReader::default(),
                    ))
                }
            }
        } else if let Some((_, _, reader)) = current.as_mut()
            && line.starts_with('{')
        {
            reader.read(format!("{line}\n").as_bytes());
        }
    }
    finish(current.take(), &mut files);
    files
}

/// `folder known cwd_json`: for each session file of the project, prints
/// `file <path> <name:size:mtime>`, then, unless that key is among the
/// known ones, the lines a listing reads.
const LIST_SH: &str = r#"dir=${PI_CODING_AGENT_DIR:-$HOME/.pi/agent}
sessions=$PI_CODING_AGENT_SESSION_DIR
if [ -z "$sessions" ] && [ -f "$dir/settings.json" ]; then
  sessions=$(sed -n 's/.*"sessionDir": *"\(\/[^"]*\)".*/\1/p' "$dir/settings.json" | head -n 1)
fi
case $sessions in /*) flat=1 ;; *) flat= sessions="$dir/sessions/$1" ;; esac
known=" $2 "
for file in "$sessions"/*.jsonl; do
  [ -f "$file" ] || continue
  if [ -n "$flat" ]; then
    head -n 1 "$file" | grep -qF "\"cwd\":$3" || continue
  fi
  size=$(wc -c < "$file" | tr -d ' ')
  modified=$(stat -c %Y "$file" 2>/dev/null || stat -f %m "$file" 2>/dev/null || echo 0)
  key="${file##*/}:$size:$modified"
  printf 'file\t%s\t%s\n' "$file" "$key"
  case $known in *" $key "*) continue ;; esac
  grep -e '"type":"session' -e '"type":"model_change"' -e '"role":"user"' "$file" | cut -c1-65536
done
echo end
"#;

/// The script that shows a pi session in a terminal, see the comment at
/// its top.
pub(crate) const ATTACH_SH: &str = include_str!("attach_pi.sh");

/// Whether `attach_pi.sh` takes `args`: `new <id> <attach name>`, `open
/// <id> <attach name>`, `again <id> <attach name>` or `fork <new id>
/// <attach name> <id>`, where `-` stands for no attach name.
pub(crate) fn valid_launch_args(args: &[String]) -> bool {
    let name_ok = |name: &str| name == "-" || valid_attach_name(name);
    match args {
        [mode, id, name] => {
            matches!(mode.as_str(), "new" | "open" | "again") && pi::valid_id(id) && name_ok(name)
        }
        [mode, id, name, source] => {
            mode == "fork" && pi::valid_id(id) && name_ok(name) && pi::valid_id(source)
        }
        _ => false,
    }
}

/// The title `attach_pi.sh` gives its tab while it starts pi.
pub(crate) const START_TITLE: &str = "pi";
/// The title `attach_pi.sh` gives its tab while it shows a note and waits
/// for Enter, as when the session runs in another terminal.
pub(crate) const MESSAGE_TITLE: &str = "pi (message)";
/// The title `zed-term` gives a tab while another tab shows its pi.
const WATCHING_TITLE: &str = "pi (watching)";

/// A tab of pi shows its session while its script or pi runs: on an SSH
/// host its task, which ends with them; here the program in front of the
/// shell, as the script runs in the shell the tab opened. A tab that shows
/// a note doesn't show the session.
pub(crate) fn tab_shows_session(terminal: &Terminal) -> bool {
    if matches!(terminal.breadcrumb_text.trim(), MESSAGE_TITLE | WATCHING_TITLE) {
        return false;
    }
    match terminal.task() {
        Some(task) => task.status == TaskStatus::Running,
        None => crate::foreground_command(terminal).is_some(),
    }
}

/// The tab runs pi itself, past `attach_pi.sh`.
pub(crate) fn tab_runs_pi(terminal: &Terminal) -> bool {
    tab_shows_session(terminal) && !tab_starts_session(terminal)
}

/// The tab waits for Enter while another tab shows its pi, which `zed-term`
/// keeps.
pub(crate) fn tab_watches(terminal: &Terminal) -> bool {
    terminal.breadcrumb_text.trim() == WATCHING_TITLE
        && terminal
            .task()
            .is_some_and(|task| task.status == TaskStatus::Running)
}

/// The tab still runs `attach_pi.sh`, before pi starts.
pub(crate) fn tab_starts_session(terminal: &Terminal) -> bool {
    terminal.breadcrumb_text.trim() == START_TITLE
}

/// How many terminals show the pi kept in the tmux server `attach_name` on
/// the host of `workspace`, besides `ours`.
pub(crate) async fn other_remote_viewers(
    workspace: &WeakEntity<Workspace>,
    attach_name: &str,
    ours: usize,
    cx: &mut AsyncApp,
) -> Result<usize> {
    anyhow::ensure!(
        valid_attach_name(attach_name),
        "not a pi attach name: {attach_name:?}"
    );
    let script = "socket=\"$HOME/.cache/zed-pi/tmux/$1\"; \
        kept=\"$HOME/.cache/zed-term/kept/$1\"; \
        if [ -f \"$kept\" ]; then sed -n 7p \"$kept\"; \
        elif [ -S \"$socket\" ] && tmux -S \"$socket\" has-session 2>/dev/null; then \
        tmux -S \"$socket\" list-clients 2>/dev/null | wc -l; else echo 0; fi";
    let output = crate::remote::run(
        workspace,
        "sh",
        &["-c", script, "sh", attach_name],
        None,
        cx,
    )
    .await?;
    let clients: usize = String::from_utf8_lossy(&output)
        .lines()
        .map(str::trim)
        .rfind(|line| !line.is_empty())
        .unwrap_or_default()
        .parse()
        .context("the host didn't count the terminals of the pi session")?;
    Ok(clients.saturating_sub(ours))
}

/// Whether `name` is an attach name the sidebar made, `pi-<uuid>`, safe to
/// put in a command line.
pub(crate) fn valid_attach_name(name: &str) -> bool {
    name.strip_prefix("pi-").is_some_and(|uuid| {
        uuid.len() == 36
            && uuid
                .chars()
                .all(|char| char.is_ascii_hexdigit() || char == '-')
    })
}

/// Ends the pi `pid` on the host of `workspace` and tells whether it
/// stopped it. With `only_if_idle`, a pi that works, or that more
/// terminals than that show, keeps running; the host checks both right
/// before it stops pi. pi ends on SIGTERM the way it does on `/quit`.
pub(crate) async fn stop_remote(
    workspace: &WeakEntity<Workspace>,
    pid: u32,
    _session_id: &str,
    attach_name: &str,
    only_if_idle: Option<usize>,
    cx: &mut AsyncApp,
) -> Result<bool> {
    let attach_name = if valid_attach_name(attach_name) {
        attach_name
    } else {
        ""
    };
    let pid = pid.to_string();
    let ours = only_if_idle
        .map(|ours| ours.to_string())
        .unwrap_or_default();
    let output = crate::remote::run(
        workspace,
        "sh",
        &["-c", STOP_SH, "sh", &pid, attach_name, &ours],
        None,
        cx,
    )
    .await?;
    stopped(&output)
}

/// [`stop_remote`] for a pi on this machine, which `zed-term` keeps where
/// this Zed carries it, through the same script.
pub(crate) async fn stop_local(
    pid: u32,
    attach_name: &str,
    only_if_idle: Option<usize>,
) -> Result<bool> {
    let attach_name = if valid_attach_name(attach_name) {
        attach_name
    } else {
        ""
    };
    let output = util::command::new_command("sh")
        .arg("-c")
        .arg(STOP_SH)
        .arg("sh")
        .arg(pid.to_string())
        .arg(attach_name)
        .arg(only_if_idle.map(|ours| ours.to_string()).unwrap_or_default())
        .stdin(util::command::Stdio::null())
        .output()
        .await?;
    stopped(&output.stdout)
}

/// Whether `STOP_SH` stopped pi, from what it printed.
fn stopped(output: &[u8]) -> Result<bool> {
    let said = String::from_utf8_lossy(output);
    match said.lines().map(str::trim).rfind(|line| !line.is_empty()) {
        Some("stopped") => Ok(true),
        Some("gone" | "busy" | "shown") => Ok(false),
        other => anyhow::bail!("stopping pi printed {other:?}"),
    }
}

/// `pid attach_name ours`: stops pi `pid` unless its running file is gone
/// or names another process, or, with `ours`, it works or more than `ours`
/// terminals show it.
const STOP_SH: &str = r#"pid=$1 keep=$2 ours=$3
dir=${PI_CODING_AGENT_DIR:-$HOME/.pi/agent}
file="$dir/zed/running/$pid.json"
[ -f "$file" ] || { echo gone; exit 0; }
if ! kill -0 "$pid" 2>/dev/null; then rm -f "$file"; echo gone; exit 0; fi
start=$(sed -n 's/.*"procStart": *"\{0,1\}\([0-9][0-9]*\).*/\1/p' "$file")
if [ -n "$start" ] && [ -r "/proc/$pid/stat" ] &&
  [ "$(sed 's/.*) //' "/proc/$pid/stat" | cut -d' ' -f20)" != "$start" ]; then
  rm -f "$file"; echo gone; exit 0
fi
socket=$HOME/.cache/zed-pi/tmux/$keep
kept=$HOME/.cache/zed-term/kept/$keep
if [ -n "$ours" ]; then
  grep -q '"state": *"\(idle\|done\|error\)"' "$file" || { echo busy; exit 0; }
  if [ -n "$keep" ] && [ -f "$kept" ]; then
    clients=$(sed -n 7p "$kept")
    [ "${clients:-0}" -gt "$ours" ] && { echo shown; exit 0; }
  elif [ -n "$keep" ] && [ -S "$socket" ]; then
    clients=$(tmux -S "$socket" list-clients 2>/dev/null | wc -l)
    [ "$clients" -gt "$ours" ] && { echo shown; exit 0; }
  fi
fi
kill -TERM "$pid" 2>/dev/null
tries=0
while kill -0 "$pid" 2>/dev/null && [ "$tries" -lt 20 ]; do sleep 0.1; tries=$((tries + 1)); done
if kill -0 "$pid" 2>/dev/null; then
  kill -9 "$pid" 2>/dev/null
  [ -n "$keep" ] && tmux -S "$socket" kill-server 2>/dev/null
fi
rm -f "$file"
echo stopped
"#;

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;

    /// Runs a host script here with `home` as the home folder, `args` after
    /// it and `stdin` on its standard input.
    fn run(script: &str, home: &Path, args: &[&str], stdin: &str) -> String {
        let input = home.join("stdin");
        std::fs::write(&input, stdin).unwrap();
        let output = futures::executor::block_on(
            util::command::new_command("sh")
                .arg("-c")
                .arg(script)
                .arg("sh")
                .args(args)
                .env("HOME", home)
                .env(
                    "PATH",
                    format!("{}:/usr/bin:/bin", home.join("bin").display()),
                )
                .env_remove("PI_CODING_AGENT_DIR")
                .env_remove("PI_CODING_AGENT_SESSION_DIR")
                .stdin(std::fs::File::open(&input).unwrap())
                .output(),
        )
        .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).into_owned()
    }

    #[test]
    fn pi_is_found_and_gets_the_extension() {
        let home = tempfile::tempdir().unwrap();
        assert_eq!(run(DETECT_SH, home.path(), &[], EXTENSION).trim(), "none");

        let bin = home.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(bin.join("pi"), "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(bin.join("pi"), std::fs::Permissions::from_mode(0o755)).unwrap();
        let agent = home.path().join(".pi/agent");
        std::fs::create_dir_all(agent.join("install")).unwrap();
        std::fs::write(agent.join("install/current-version"), "1.5.0\n").unwrap();
        let said = run(DETECT_SH, home.path(), &[], EXTENSION);
        let fields: Vec<&str> = said.trim().split('\t').collect();
        assert_eq!(fields[0], "pi");
        assert!(fields[1].ends_with("/bin/pi"), "{said}");
        assert_eq!(fields[3], "1.5.0");
        assert_eq!(fields[4], "written");
        let extension = agent.join("extensions/zed-sidebar.ts");
        assert_eq!(std::fs::read_to_string(&extension).unwrap(), EXTENSION);
        assert!(agent.join("zed/running").is_dir() && agent.join("zed/inbox").is_dir());

        // The same version again: left as it is.
        assert!(
            run(DETECT_SH, home.path(), &[], EXTENSION)
                .trim()
                .ends_with("\tcurrent")
        );
        // An older one is replaced, someone else's file stays.
        std::fs::write(&extension, "// zed-sidebar-extension-version: 0\nold\n").unwrap();
        assert!(
            run(DETECT_SH, home.path(), &[], EXTENSION)
                .trim()
                .ends_with("\twritten")
        );
        assert_eq!(std::fs::read_to_string(&extension).unwrap(), EXTENSION);
        std::fs::write(&extension, "mine\n").unwrap();
        assert!(
            run(DETECT_SH, home.path(), &[], EXTENSION)
                .trim()
                .ends_with("\tforeign")
        );
        assert_eq!(std::fs::read_to_string(&extension).unwrap(), "mine\n");
    }

    #[test]
    fn images_go_beside_the_text() {
        assert_eq!(
            split_images("look at @/tmp/zed-uploads/a.png and @src/main.rs"),
            (
                "look at  and @src/main.rs".to_string(),
                vec!["/tmp/zed-uploads/a.png".to_string()]
            )
        );
        assert_eq!(
            split_images(r#"@"/tmp/my shots/b.JPG" what is this"#),
            (
                "what is this".to_string(),
                vec!["/tmp/my shots/b.JPG".to_string()]
            )
        );
        assert_eq!(
            split_images("mail me@example.com"),
            ("mail me@example.com".to_string(), vec![])
        );
    }

    #[test]
    fn a_message_goes_through_the_inbox() {
        let home = tempfile::tempdir().unwrap();
        // No inbox: no pi runs.
        assert_eq!(
            run(DELIVER_SH, home.path(), &["7", "1-a"], "{}").trim(),
            "failed pi isn't running"
        );
        // Nothing takes it: it comes back.
        let inbox = home.path().join(".pi/agent/zed/inbox/7");
        std::fs::create_dir_all(&inbox).unwrap();
        assert_eq!(
            run(DELIVER_SH, home.path(), &["7", "1-b"], "{}").trim(),
            "failed pi didn't respond"
        );
        assert!(inbox.join("1-b.cancelled").exists());
        // Taken, as the extension renames it, then turned down.
        let taker = std::thread::spawn({
            move || {
                for _ in 0..100 {
                    if inbox.join("1-c.json").exists() {
                        std::fs::rename(inbox.join("1-c.json"), inbox.join("1-c.taking")).unwrap();
                        std::fs::write(
                            inbox.join("1-c.failed"),
                            r#"{"reason":"the session changed"}"#,
                        )
                        .unwrap();
                        std::fs::remove_file(inbox.join("1-c.taking")).unwrap();
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
            }
        });
        assert_eq!(
            run(DELIVER_SH, home.path(), &["7", "1-c"], r#"{"text":"hi"}"#).trim(),
            "failed the session changed"
        );
        taker.join().unwrap();
    }

    #[test]
    fn the_extension_goes_in_once() {
        let agent = tempfile::tempdir().unwrap();
        let path = agent.path().join("extensions/zed-sidebar.ts");
        install_extension(agent.path()).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), EXTENSION);
        assert!(agent.path().join("zed/inbox").is_dir());
        std::fs::write(&path, "// zed-sidebar-extension-version: 0\nold").unwrap();
        install_extension(agent.path()).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), EXTENSION);
        std::fs::write(&path, "mine").unwrap();
        install_extension(agent.path()).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "mine");
    }

    #[test]
    fn running_files_of_ended_pis_go() {
        let home = tempfile::tempdir().unwrap();
        let agent = home.path().join(".pi/agent");
        let running = agent.join("zed/running");
        std::fs::create_dir_all(&running).unwrap();
        let pid = std::process::id();
        let stat = std::fs::read_to_string("/proc/self/stat").unwrap_or_default();
        let start = stat
            .rsplit_once(") ")
            .and_then(|(_, rest)| rest.split(' ').nth(19))
            .unwrap_or("")
            .to_string();
        std::fs::write(
            running.join(format!("{pid}.json")),
            format!(
                "{{\"format\":1,\"pid\":{pid},\n\"procStart\":\"{start}\",\"sessionId\":\"s1\",\"cwd\":\"/w\",\"state\":\"idle\"}}"
            ),
        )
        .unwrap();
        // A process that ended, and one whose pid another process has now.
        std::fs::write(
            running.join("999999999.json"),
            r#"{"format":1,"pid":999999999,"sessionId":"s2","cwd":"/w","state":"idle"}"#,
        )
        .unwrap();
        std::fs::create_dir_all(agent.join("zed/inbox/999999999")).unwrap();
        std::fs::write(
            running.join("1.json"),
            r#"{"format":1,"pid":1,"procStart":"1","sessionId":"s3","cwd":"/w","state":"idle"}"#,
        )
        .unwrap();
        std::fs::write(running.join(format!("{pid}.json.tmp")), "half").unwrap();
        let said = run(RUNNING_SH, home.path(), &[], "");
        let live = pi::parse_running(
            &said
                .lines()
                .filter_map(|line| line.strip_prefix("pi\t"))
                .map(|line| format!("{line}\n"))
                .collect::<String>(),
            Some("devbox"),
        );
        assert_eq!(live.keys().collect::<Vec<_>>(), ["s1"]);
        assert!(said.lines().any(|line| line == "end"));
        assert!(!running.join("999999999.json").exists());
        assert!(!agent.join("zed/inbox/999999999").exists());
        if std::path::Path::new("/proc/1/stat").exists() {
            assert!(
                !running.join("1.json").exists(),
                "pid 1 started at another time"
            );
        }
    }

    #[test]
    fn a_folders_sessions_come_over_once() {
        let home = tempfile::tempdir().unwrap();
        let root = "/home/u/my app";
        let folder = pi::session_folder_name(root);
        let sessions = home.path().join(".pi/agent/sessions").join(&folder);
        std::fs::create_dir_all(&sessions).unwrap();
        let file = sessions.join("2026-11-05T06-51-19-698Z_s1.jsonl");
        std::fs::write(
            &file,
            format!(
                "{}\n{}\n{}\n",
                format_args!(r#"{{"type":"session","version":3,"id":"s1","timestamp":"2026-11-05T06:51:19.698Z","cwd":"{root}"}}"#),
                r#"{"type":"message","id":"a","timestamp":"2026-11-05T06:51:20.000Z","message":{"role":"assistant","content":"tool output"}}"#,
                r#"{"type":"message","id":"b","timestamp":"2026-11-05T06:51:21.000Z","message":{"role":"user","content":"fix the build"}}"#,
            ),
        )
        .unwrap();
        let cwd_json = serde_json::to_string(root).unwrap();
        let said = run(LIST_SH, home.path(), &[&folder, "", &cwd_json], "");
        assert!(
            !said.contains("tool output"),
            "only the lines a listing reads: {said}"
        );
        let files = parse_listing(&said, "devbox", &ListedFiles::default());
        let (key, session) = &files[file.to_str().unwrap()];
        let session = session.as_ref().unwrap();
        assert_eq!(session.title, "fix the build");
        assert_eq!(session.host.as_deref(), Some("devbox"));
        assert_eq!(session.agent, claude_sessions::Agent::Pi);

        // Listed again unchanged, only its name comes over.
        let again = run(LIST_SH, home.path(), &[&folder, key, &cwd_json], "");
        assert!(!again.contains("fix the build"), "{again}");
        let files = parse_listing(&again, "devbox", &files);
        assert_eq!(
            files[file.to_str().unwrap()].1.as_ref().unwrap().title,
            "fix the build"
        );

        // A folder of sessions you chose has them side by side.
        let chosen = home.path().join("chosen");
        std::fs::create_dir_all(&chosen).unwrap();
        std::fs::copy(&file, chosen.join("x_s1.jsonl")).unwrap();
        std::fs::write(
            chosen.join("y_s2.jsonl"),
            r#"{"type":"session","version":3,"id":"s2","cwd":"/elsewhere"}
"#,
        )
        .unwrap();
        std::fs::write(
            home.path().join(".pi/agent/settings.json"),
            format!(r#"{{"sessionDir":"{}"}}"#, chosen.display()),
        )
        .unwrap();
        let said = run(LIST_SH, home.path(), &[&folder, "", &cwd_json], "");
        let files = parse_listing(&said, "devbox", &ListedFiles::default());
        assert_eq!(files.len(), 1, "{said}");
    }

    #[test]
    fn a_pi_that_went_down_with_its_host_starts_again() {
        const ID: &str = "3a018393-a231-48d5-95ed-c9f54b689521";
        const KEEP: &str = "pi-3a018393";
        // A host where the sidebar's `zed-term` and pi are stand-ins that
        // write how they were called.
        let host = || {
            let home = tempfile::tempdir().unwrap();
            let bin = home.path().join("bin");
            let keeper = home.path().join(".cache/zed-term/bin/keeper");
            std::fs::create_dir_all(&bin).unwrap();
            std::fs::create_dir_all(keeper.parent().unwrap()).unwrap();
            for (path, name) in [
                (bin.join("pi"), "pi"),
                (keeper, "keeper"),
                (bin.join("tmux"), "tmux"),
            ] {
                std::fs::write(
                    &path,
                    format!("#!/bin/sh\necho \"{name} $*\" >> \"$HOME/calls\"\nexit 1\n"),
                )
                .unwrap();
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
            let sessions = home.path().join(".pi/agent/sessions/--w--");
            std::fs::create_dir_all(&sessions).unwrap();
            std::fs::write(
                sessions.join(format!("2026-11-08_{ID}.jsonl")),
                format!(
                    "{{\"type\":\"session\",\"cwd\":\"{}\"}}\n",
                    home.path().display()
                ),
            )
            .unwrap();
            home
        };
        // What the keeper wrote before the host went down; pi's own exit
        // and Stop remove it.
        let kept = |home: &Path| {
            let record = home.join(".cache/zed-term/kept").join(KEEP);
            std::fs::create_dir_all(record.parent().unwrap()).unwrap();
            let keeper = home.join(".cache/zed-term/bin/keeper");
            std::fs::write(
                &record,
                format!("1\n/w\n1\nkeeper\n1\n{}\n1\n/gone\n", keeper.display()),
            )
            .unwrap();
        };
        let again = |home: &Path| {
            let output = futures::executor::block_on(
                util::command::new_command("sh")
                    .arg("-c")
                    .arg(ATTACH_SH)
                    .arg("sh")
                    .args(["again", ID, KEEP])
                    .env("HOME", home)
                    .env(
                        "PATH",
                        format!("{}:/usr/bin:/bin", home.join("bin").display()),
                    )
                    .env_remove("PI_CODING_AGENT_DIR")
                    .env_remove("PI_CODING_AGENT_SESSION_DIR")
                    .env_remove("ZED_TERM_TAKE")
                    .env("ZED_TERM_KEEPER", "keeper")
                    .env("ZED_TERM_INSTALL", "i")
                    .env("ZED_TERM_PROCESS", "p")
                    .env("ZED_TERM_TAB", "t")
                    .stdin(util::command::Stdio::null())
                    .output(),
            )
            .unwrap();
            let calls = std::fs::read_to_string(home.join("calls")).unwrap_or_default();
            (calls, String::from_utf8_lossy(&output.stdout).into_owned())
        };

        // After the host's reboot: the keeper's record stayed, and the
        // host's reader already removed pi's running file.
        let rebooted = host();
        kept(rebooted.path());
        let (calls, _) = again(rebooted.path());
        assert!(
            calls.starts_with(&format!(
                "keeper attach {KEEP} --install i --process p --tab t --new --kind pi"
            )),
            "{calls}"
        );
        assert!(
            calls.contains(&format!("pi --session {}", rebooted.path().display())),
            "{calls}"
        );

        // pi still runs under the keeper: the tab shows it.
        let running = host();
        kept(running.path());
        let folder = running.path().join(".pi/agent/zed/running");
        std::fs::create_dir_all(&folder).unwrap();
        let pid = std::process::id();
        let stat = std::fs::read_to_string("/proc/self/stat").unwrap_or_default();
        let start = stat
            .rsplit_once(") ")
            .and_then(|(_, rest)| rest.split(' ').nth(19))
            .unwrap_or("")
            .to_string();
        std::fs::write(
            folder.join(format!("{pid}.json")),
            format!(r#"{{"format":1,"pid":{pid},"procStart":"{start}","sessionId":"{ID}","cwd":"/w","state":"idle","keep":"{KEEP}"}}"#),
        )
        .unwrap();
        let (calls, _) = again(running.path());
        assert_eq!(
            calls.lines().next(),
            Some(
                format!(
                    "keeper attach {KEEP} --install i --process p --tab t --kind pi --pass-exit"
                )
                .as_str()
            )
        );

        // Stop ended it: the tab says so and starts nothing.
        let stopped = host();
        let (calls, said) = again(stopped.path());
        assert!(
            !calls.contains("pi --session") && !calls.contains("keeper attach"),
            "{calls}"
        );
        assert!(
            said.contains("This session stopped while the connection was away."),
            "{said}"
        );
    }
}

/// How often the sidebar looks for pi on this machine.
#[cfg_attr(test, allow(dead_code))]
const DETECT_LOCAL_INTERVAL: Duration = Duration::from_secs(60);

/// Looks for pi on this machine now and every minute, and puts the
/// extension in its folder, as [`detect`] does on a host.
#[cfg_attr(test, allow(dead_code))]
pub(crate) fn watch_local(
    store: &gpui::Entity<claude_sessions::ClaudeSessionStore>,
    cx: &mut gpui::App,
) {
    static STARTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if STARTED.swap(true, std::sync::atomic::Ordering::SeqCst) {
        return;
    }
    let store = store.downgrade();
    cx.spawn(async move |cx| {
        loop {
            let found = cx
                .background_executor()
                .spawn(async { detect_local() })
                .await;
            let noted = store.update(cx, |store, cx| {
                store.set_installed(None, claude_sessions::Agent::Pi, found, cx)
            });
            if noted.is_err() {
                break;
            }
            cx.background_executor().timer(DETECT_LOCAL_INTERVAL).await;
        }
    })
    .detach();
}

#[cfg_attr(test, allow(dead_code))]
fn detect_local() -> bool {
    let home = util::paths::home_dir();
    let executable = |path: &Path| {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::metadata(path)
            .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
    };
    let on_path = std::env::var_os("PATH")
        .is_some_and(|path| std::env::split_paths(&path).any(|dir| executable(&dir.join("pi"))));
    let found = on_path
        || [".pi/agent/bin/pi", "bin/pi", ".local/bin/pi"]
            .iter()
            .any(|path| executable(&home.join(path)));
    if found {
        install_extension(&pi::agent_dir()).log_err();
    }
    found
}

/// Puts the extension in `agent_dir/extensions` when it isn't there or is
/// older, and makes the folders it writes to. A file of the same name
/// without the version line is someone else's and stays.
fn install_extension(agent_dir: &Path) -> Result<()> {
    const MARKER: &str = "// zed-sidebar-extension-version: ";
    let version = |text: &str| -> Option<u32> {
        text.lines()
            .next()?
            .strip_prefix(MARKER)?
            .trim()
            .parse()
            .ok()
    };
    std::fs::create_dir_all(agent_dir.join("zed").join("running"))?;
    std::fs::create_dir_all(agent_dir.join("zed").join("inbox"))?;
    let path = agent_dir.join("extensions").join("zed-sidebar.ts");
    let ours = version(EXTENSION).context("the extension has no version line")?;
    match std::fs::read_to_string(&path) {
        Ok(existing) => match version(&existing) {
            Some(theirs) if theirs >= ours => return Ok(()),
            Some(_) => {}
            None => {
                log::warn!("{} isn't the sidebar's, so it stays", path.display());
                return Ok(());
            }
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    std::fs::create_dir_all(agent_dir.join("extensions"))?;
    let temp = path.with_extension("zed-tmp");
    std::fs::write(&temp, EXTENSION)?;
    std::fs::rename(&temp, &path)?;
    log::info!("claude sidebar put its pi extension in {}", path.display());
    Ok(())
}
