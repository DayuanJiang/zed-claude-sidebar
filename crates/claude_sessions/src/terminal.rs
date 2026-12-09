//! Terminals the sidebar started: on an SSH host a shell kept by `zed-term`
//! (or, from older versions, in a tmux server of its own), elsewhere a shell
//! in its tab. Where its shell runs, each has a record: a kept one
//! `~/.cache/zed-term/kept/<id>`, which `zed-term` writes, the others
//! `~/.cache/zed-term/running/<id>`, whose lines are the shell's pid, the
//! project folder, when it started, and `tmux` or `-`. [`READ_SH`] reads the
//! records with what each shell runs now, here and on hosts.

use crate::{Agent, JobState, LiveSession, LiveStatus, Reported};
use collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// Whether `id` is a terminal's id, a uuid, safe to put in a command line.
pub fn valid_id(id: &str) -> bool {
    id.len() == 36
        && id
            .chars()
            .all(|char| char.is_ascii_hexdigit() || char == '-')
}

/// `~/.cache/zed-term` on this machine.
pub fn state_dir() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_default()
        .join(".cache")
        .join("zed-term")
}

/// Records terminal `id`, whose shell `pid` runs in its tab on this machine
/// in the project folder `folder`.
pub fn record_local(id: &str, pid: u32, folder: &Path) -> std::io::Result<()> {
    let running = state_dir().join("running");
    std::fs::create_dir_all(&running)?;
    let started = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let temp = running.join(format!("{id}.tmp"));
    std::fs::write(
        &temp,
        format!("{pid}\n{}\n{started}\n-\n", folder.display()),
    )?;
    std::fs::rename(temp, running.join(id))
}

/// Prints `home <home>`, then `term <id> <pid> <keeper|tmux|-> <started> <clients>
/// <folder> <cwd> <command>` with tabs for each terminal whose shell still
/// runs, `command` being what runs in front of the shell, if anything, with
/// `status <id> <state> <kind> <progress> <since> <ran> <command> <msg>` after
/// it when `zed-term` keeps it and its programs told something (see
/// `crates/zed_term/src/status.rs`), and `end`. The records of shells that
/// ended go, also those of the Claude and pi sessions `zed-term` keeps
/// (`kept/claude-<job>`, `kept/pi-<id>`), which are otherwise passed over:
/// a host's reader runs this every 2 to 5 seconds and this machine's store
/// every 5, and on 2026-11-18 it started 341 processes each time on the
/// devbox (0.34 s of CPU), most of them `sed` and `ps` for 18 records of
/// Claude sessions that [`parse`] then dropped. The shell reads a record's
/// lines itself, so only what a terminal runs and where takes a program.
pub const READ_SH: &str = r#"state=$HOME/.cache/zed-term
printf 'home\t%s\n' "$HOME"
for file in "$state"/running/* "$state"/kept/*; do
  [ -f "$file" ] || continue
  case $file in *.tmp | *.lock) continue ;; esac
  id=${file##*/}
  pid= folder= started= keep= tabs=
  {
    IFS= read -r pid; IFS= read -r folder; IFS= read -r started; IFS= read -r keep
    IFS= read -r keeper; IFS= read -r program; IFS= read -r tabs
  } < "$file"
  case $pid in '' | *[!0-9]*) rm -f "$file"; continue ;; esac
  if ! kill -0 "$pid" 2>/dev/null; then rm -f "$file"; continue; fi
  # A terminal's id is a uuid, see `valid_id`.
  case $id in *[!0-9a-fA-F-]*) continue ;; esac
  [ "${#id}" -eq 36 ] || continue
  front=$(ps -o tpgid= -p "$pid" 2>/dev/null | tr -d ' ')
  command=
  case $front in
    '' | 0 | *[!0-9]* | "$pid") ;;
    *) command=$(ps -o args= -p "$front" 2>/dev/null | head -n 1 | tr '\t' ' ') ;;
  esac
  if [ -d "/proc/$pid" ]; then
    cwd=$(readlink "/proc/$pid/cwd" 2>/dev/null)
  else
    cwd=$(lsof -a -p "$pid" -d cwd -Fn 2>/dev/null | sed -n 's/^n//p' | head -n 1)
  fi
  clients=0
  if [ "$keep" = tmux ]; then
    clients=$(tmux -S "$state/tmux/$id" list-clients 2>/dev/null | wc -l | tr -d ' ')
  elif [ "$keep" = keeper ]; then
    clients=$tabs
  fi
  printf 'term\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\n' "$id" "$pid" "$keep" "$started" "$clients" "$folder" "$cwd" "$command"
  status=$state/status/$id
  if [ "$keep" = keeper ] && [ -f "$status" ]; then
    awk -v id="$id" '{
      key = $0; sub(/=.*/, "", key)
      if (!(key in fields)) { value = substr($0, length(key) + 2); gsub(/\t/, " ", value); fields[key] = value }
    }
    END {
      printf "status\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\n", id, fields["state"], fields["kind"], fields["progress"], fields["since"], fields["ran"], fields["command"], fields["msg"]
    }' "$status"
  fi
done
echo end
"#;

/// The terminals [`READ_SH`] printed, by id, on `host` or this machine.
pub fn parse(output: &str, host: Option<&str>) -> anyhow::Result<HashMap<String, LiveSession>> {
    anyhow::ensure!(
        output.lines().any(|line| line.trim() == "end"),
        "reading the terminals printed no end"
    );
    let home = output
        .lines()
        .find_map(|line| line.strip_prefix("home\t"))
        .map(PathBuf::from);
    let statuses: HashMap<&str, Vec<&str>> = output
        .lines()
        .filter_map(|line| line.strip_prefix("status\t"))
        .filter_map(|fields| {
            let fields: Vec<&str> = fields.splitn(8, '\t').collect();
            (fields.len() == 8).then(|| (fields[0], fields[1..].to_vec()))
        })
        .collect();
    let mut terminals = HashMap::default();
    for line in output.lines() {
        let Some(fields) = line.strip_prefix("term\t") else {
            continue;
        };
        let fields: Vec<&str> = fields.splitn(8, '\t').collect();
        let [id, pid, keep, started, _clients, folder, cwd, command] = fields[..] else {
            continue;
        };
        let (Ok(pid), true) = (pid.parse::<u32>(), valid_id(id)) else {
            continue;
        };
        let started = started
            .parse::<u64>()
            .ok()
            .map(|seconds| SystemTime::UNIX_EPOCH + Duration::from_secs(seconds));
        let folder = PathBuf::from(folder);
        let cwd = (!cwd.is_empty()).then(|| PathBuf::from(cwd));
        let command = short_command(command.trim());
        let kept = keep == "tmux" || keep == "keeper";
        let reported = statuses
            .get(id)
            .and_then(|fields| ProgramStatus::parse(fields));
        let mut name = title(&folder, cwd.as_deref(), &command, home.as_deref());
        let mut activity = activity(cwd.as_deref(), &command, home.as_deref());
        let mut status = LiveStatus::Idle;
        let mut status_since = started;
        let mut job = None;
        if let Some(reported) = &reported {
            status = reported.live_status();
            status_since = Some(reported.since);
            job = reported.job_state();
            if let Some(line) = reported.line() {
                activity = line;
            }
            // A command that ended is what the row is about until you look.
            if command.is_empty()
                && let Some(ended) = reported.command.as_deref().filter(|ended| !ended.is_empty())
            {
                name = ended.to_string();
            }
        }
        terminals.insert(
            id.to_string(),
            LiveSession {
                pid,
                // What the terminal's programs tell zed-term, if anything; a
                // terminal has no turns of its own.
                status,
                status_since,
                cwd: folder.clone(),
                started_at: started,
                host: host.map(str::to_string),
                background: kept,
                name: Some(name),
                running_command: !command.is_empty(),
                job_id: if kept { id.to_string() } else { String::new() },
                tmux: None,
                version: None,
                job,
                wakeup_at: None,
                agent: Agent::Terminal,
                plain: false,
                name_derived: false,
                reported: Some(Reported {
                    activity: Some(activity),
                    ..Reported::default()
                }),
            },
        );
    }
    Ok(terminals)
}

/// What a kept terminal's programs told `zed-term`, from its `status` line.
#[derive(Debug, PartialEq)]
struct ProgramStatus {
    state: String,
    kind: String,
    progress: Option<u8>,
    since: SystemTime,
    ran: Option<Duration>,
    /// A command that ended, its name as a title shows it.
    command: Option<String>,
    msg: Option<String>,
}

impl ProgramStatus {
    fn parse(fields: &[&str]) -> Option<ProgramStatus> {
        let [state, kind, progress, since, ran, command, msg] = fields[..] else {
            return None;
        };
        let state = state.trim();
        if !matches!(state, "idle" | "working" | "done" | "blocked" | "error") {
            return None;
        }
        let text = |text: &str| Some(text.trim().to_string()).filter(|text| !text.is_empty());
        Some(ProgramStatus {
            state: state.to_string(),
            kind: kind.trim().to_string(),
            progress: progress.trim().parse().ok().filter(|progress| *progress <= 100),
            since: since
                .trim()
                .parse::<u64>()
                .ok()
                .map_or(SystemTime::now(), |seconds| {
                    SystemTime::UNIX_EPOCH + Duration::from_secs(seconds)
                }),
            ran: ran.trim().parse().ok().map(Duration::from_secs),
            command: text(command).map(|command| short_command(&command)),
            msg: text(msg),
        })
    }

    fn live_status(&self) -> LiveStatus {
        match (self.state.as_str(), self.kind.as_str()) {
            ("working", _) => LiveStatus::Working,
            ("blocked", "permission") => LiveStatus::NeedsPermission,
            ("blocked", _) => LiveStatus::NeedsInput,
            _ => LiveStatus::Idle,
        }
    }

    /// How its work ended, in the fields pi's rows and background Claude
    /// sessions use, so marks and sounds work the same.
    fn job_state(&self) -> Option<JobState> {
        let job = match self.state.as_str() {
            "done" => JobState {
                state: Some("done".into()),
                tempo: Some("idle".into()),
                ..JobState::default()
            },
            "error" => JobState {
                state: Some("failed".into()),
                tempo: Some("idle".into()),
                detail: self.line(),
                ..JobState::default()
            },
            "blocked" => JobState {
                state: Some("blocked".into()),
                tempo: Some("blocked".into()),
                needs: Some(
                    self.msg
                        .clone()
                        .unwrap_or_else(|| "A program in this terminal waits for you".into()),
                ),
                ..JobState::default()
            },
            _ => return None,
        };
        Some(JobState {
            updated_at: Some(self.since),
            ..job
        })
    }

    /// The row's second line: the program's own words, or what ended.
    fn line(&self) -> Option<String> {
        let progress = self.progress.map(|progress| format!("{progress}%"));
        match (&self.msg, &self.command) {
            (Some(msg), _) => Some(match progress {
                Some(progress) => format!("{msg} · {progress}"),
                None => msg.clone(),
            }),
            (None, Some(command)) => {
                let after = self.ran.map(|ran| format!(" after {}", duration(ran))).unwrap_or_default();
                Some(match self.state.as_str() {
                    "error" => format!("{command} failed{after}"),
                    _ => format!("{command} finished{after}"),
                })
            }
            (None, None) => match self.state.as_str() {
                "working" => Some(match progress {
                    Some(progress) => format!("working · {progress}"),
                    None => "working".to_string(),
                }),
                _ => None,
            },
        }
    }
}

fn duration(duration: Duration) -> String {
    let seconds = duration.as_secs();
    match seconds {
        0..60 => format!("{seconds} s"),
        60..3600 => format!("{} min", seconds / 60),
        _ => format!("{} h {} min", seconds / 3600, seconds % 3600 / 60),
    }
}

/// A command line as a title shows it: the program and at most two plain
/// words after it (a subcommand or a script's name), without the options
/// and values that could hold a password or token. Wrappers such as `sudo`
/// and `env`, with their options and assignments, go.
pub fn short_command(line: &str) -> String {
    const WRAPPERS: &[&str] = &[
        "sudo", "env", "nice", "nohup", "time", "command", "exec", "stdbuf", "timeout",
        "caffeinate",
    ];
    let base = |word: &str| word.rsplit('/').next().unwrap_or(word).to_string();
    let plain = |word: &str| {
        (1..=24).contains(&word.len())
            && !word.starts_with('-')
            && word
                .chars()
                .all(|character| character.is_alphanumeric() || "._+-/".contains(character))
    };
    let mut words = line.split_whitespace().peekable();
    let mut program = None;
    while let Some(word) = words.next() {
        let name = base(word);
        if WRAPPERS.contains(&name.as_str()) {
            while let Some(next) = words.peek() {
                let duration = matches!(name.as_str(), "timeout" | "nice")
                    && next.chars().next().is_some_and(|first| first.is_ascii_digit());
                if next.starts_with('-') || next.contains('=') || duration {
                    words.next();
                } else {
                    break;
                }
            }
            continue;
        }
        if word.contains('=') {
            continue;
        }
        program = Some(name);
        break;
    }
    let Some(program) = program.filter(|program| !program.is_empty()) else {
        return String::new();
    };
    let mut shown = vec![program];
    for word in words.take(2) {
        if !plain(word) {
            break;
        }
        let name = base(word.trim_end_matches('/'));
        if name.is_empty() {
            break;
        }
        shown.push(name);
    }
    shown.join(" ")
}

/// What runs in front of the shell, or where the shell is: the project's
/// name in its folder ("~" for the home folder's project, as its header
/// reads), the path below it, or the full path elsewhere.
fn title(folder: &Path, cwd: Option<&Path>, command: &str, home: Option<&Path>) -> String {
    if !command.is_empty() {
        return command.to_string();
    }
    let name = || {
        if home == Some(folder) {
            return "~".to_string();
        }
        folder.file_name().map_or_else(
            || folder.display().to_string(),
            |name| name.to_string_lossy().into(),
        )
    };
    match cwd {
        None => name(),
        Some(cwd) if cwd == folder => name(),
        Some(cwd) => match cwd.strip_prefix(folder) {
            Ok(below) => below.display().to_string(),
            Err(_) => cwd.display().to_string(),
        },
    }
}

/// The row's line under the title: "running in <folder>" or "idle".
fn activity(cwd: Option<&Path>, command: &str, home: Option<&Path>) -> String {
    if command.is_empty() {
        return "idle".to_string();
    }
    let Some(cwd) = cwd else {
        return "running".to_string();
    };
    let shown = match home.and_then(|home| cwd.strip_prefix(home).ok()) {
        Some(below) if below.as_os_str().is_empty() => "~".to_string(),
        Some(below) => format!("~/{}", below.display()),
        None => cwd.display().to_string(),
    };
    format!("running in {shown}")
}

/// What reading this machine's terminals keeps between scans: the store
/// scans on every change of Claude's files, and [`READ_SH`] runs `ps` for
/// each terminal.
#[derive(Default)]
pub struct ScanCache {
    read: Option<(std::time::Instant, HashMap<String, LiveSession>)>,
}

/// How long a read of this machine's terminals stays good for.
const SCAN_GOOD_FOR: Duration = Duration::from_secs(2);

/// The terminals running on this machine.
pub fn scan_local(cache: &mut ScanCache) -> HashMap<String, LiveSession> {
    let has_records = ["running", "kept"].iter().any(|folder| {
        std::fs::read_dir(state_dir().join(folder))
            .map(|mut entries| entries.next().is_some())
            .unwrap_or(false)
    });
    if !has_records {
        cache.read = None;
        return HashMap::default();
    }
    if let Some((at, terminals)) = &cache.read
        && at.elapsed() < SCAN_GOOD_FOR
    {
        return terminals.clone();
    }
    // This runs on the store's scan thread, which reads files the same way.
    let output = futures::executor::block_on(
        util::command::new_command("sh")
            .arg("-c")
            .arg(READ_SH)
            .stdin(util::command::Stdio::null())
            .stderr(util::command::Stdio::null())
            .output(),
    );
    let terminals = match output {
        Ok(output) => match parse(&String::from_utf8_lossy(&output.stdout), None) {
            Ok(terminals) => terminals,
            Err(error) => {
                log::warn!("Couldn't read this machine's terminals: {error:#}");
                HashMap::default()
            }
        },
        Err(error) => {
            log::warn!("Couldn't read this machine's terminals: {error}");
            HashMap::default()
        }
    };
    cache.read = Some((std::time::Instant::now(), terminals.clone()));
    terminals
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    const ID: &str = "0b4f9c1e-2d7a-4e7b-9c3a-6f1d2e3a4b5c";

    #[test]
    fn a_terminal_is_titled_after_what_it_runs_or_where_it_is() {
        let output = format!(
            "home\t/home/u\nterm\t{ID}\t42\ttmux\t1000\t1\t/home/u/app\t/home/u/app/web\tnpm run dev\n\
             term\t{}\t43\t-\t1001\t0\t/home/u/app\t/home/u/app/web\t\n\
             term\t{}\t44\t-\t1002\t0\t/home/u/app\t/home/u/app\t\n\
             term\t{}\t46\t-\t1004\t0\t/home/u\t/home/u\t\n\
             term\tnot-an-id\t45\t-\t1003\t0\t/home/u/app\t/home/u/app\t\nend\n",
            ID.replace('0', "1"),
            ID.replace('0', "2"),
            ID.replace('0', "3"),
        );
        let terminals = parse(&output, Some("box")).unwrap();
        assert_eq!(terminals.len(), 4);
        // One of the home folder's project is titled as its header.
        assert_eq!(
            terminals[&ID.replace('0', "3")].name.as_deref(),
            Some("~")
        );
        let kept = &terminals[ID];
        assert_eq!(kept.name.as_deref(), Some("npm run dev"));
        assert_eq!(kept.cwd, PathBuf::from("/home/u/app"));
        assert!(kept.background && kept.running_command);
        assert_eq!(kept.job_id, ID);
        assert_eq!(kept.status, LiveStatus::Idle);
        assert_eq!(
            kept.reported
                .as_ref()
                .and_then(|reported| reported.activity.as_deref()),
            Some("running in ~/app/web")
        );
        let below = &terminals[&ID.replace('0', "1")];
        assert_eq!(below.name.as_deref(), Some("web"));
        assert!(!below.background && below.job_id.is_empty());
        assert_eq!(
            below
                .reported
                .as_ref()
                .and_then(|reported| reported.activity.as_deref()),
            Some("idle")
        );
        assert_eq!(
            terminals[&ID.replace('0', "2")].name.as_deref(),
            Some("app")
        );
        assert!(parse("home\t/h\n", None).is_err());
    }

    #[test]
    fn a_title_keeps_no_options_or_values() {
        for (line, title) in [
            ("npm run dev", "npm run dev"),
            ("cargo build --release", "cargo build"),
            ("python3 /home/u/app/server.py --port 8000", "python3 server.py"),
            ("ssh devbox", "ssh devbox"),
            ("ssh -i key me@host", "ssh"),
            ("curl -H Authorization: Bearer sk-live-8f2a https://api.example.com", "curl"),
            ("mysql -uroot -pHunter2 prod", "mysql"),
            ("sudo apt upgrade -y", "apt upgrade"),
            ("env TOKEN=abc123 cargo test", "cargo test"),
            ("timeout 30 make check", "make check"),
            ("git commit -m secret", "git commit"),
            ("docker run nginx:latest", "docker run"),
            ("/usr/bin/vim notes.md", "vim notes.md"),
            ("FOO=1", ""),
            ("", ""),
        ] {
            assert_eq!(short_command(line), title, "{line}");
        }
    }

    #[test]
    fn what_a_terminal_s_programs_tell_shows_on_its_row() {
        let other = ID.replace('0', "1");
        let third = ID.replace('0', "2");
        let output = format!(
            "home\t/home/u\n\
             term\t{ID}\t42\tkeeper\t1000\t1\t/home/u/app\t/home/u/app\tclaude\n\
             status\t{ID}\tblocked\tpermission\t\t1700000000\t\t\tAllow Bash: npm install?\n\
             term\t{other}\t43\tkeeper\t1000\t1\t/home/u/app\t/home/u/app\t\n\
             status\t{other}\tdone\t\t\t1700000100\t725\tcargo build --release\t\n\
             term\t{third}\t44\tkeeper\t1000\t1\t/home/u/app\t/home/u/app\tcargo test\n\
             status\t{third}\tworking\t\t42\t1700000200\t\t\t\n\
             end\n"
        );
        let terminals = parse(&output, Some("box")).unwrap();
        let line = |id: &str| {
            terminals[id]
                .reported
                .as_ref()
                .and_then(|reported| reported.activity.clone())
        };
        let blocked = &terminals[ID];
        assert_eq!(blocked.status, LiveStatus::NeedsPermission);
        assert_eq!(blocked.job.as_ref().and_then(|job| job.state.as_deref()), Some("blocked"));
        assert_eq!(line(ID).as_deref(), Some("Allow Bash: npm install?"));
        let done = &terminals[&other];
        assert_eq!(done.status, LiveStatus::Idle);
        assert_eq!(done.job.as_ref().and_then(|job| job.state.as_deref()), Some("done"));
        assert_eq!(done.name.as_deref(), Some("cargo build"));
        assert_eq!(line(&other).as_deref(), Some("cargo build finished after 12 min"));
        assert_eq!(
            done.status_since,
            Some(SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_100))
        );
        let working = &terminals[&third];
        assert_eq!(working.status, LiveStatus::Working);
        assert_eq!(line(&third).as_deref(), Some("working · 42%"));
    }

    /// The script finds a recorded shell, what runs in front of it and
    /// where it is, and drops the record of one that ended.
    #[test]
    #[allow(
        clippy::disallowed_methods,
        reason = "the script reads a real process, which the test starts and waits for"
    )]
    fn the_script_reads_running_shells_and_drops_ended_ones() {
        let home = tempfile::tempdir().unwrap();
        let running = home.path().join(".cache/zed-term/running");
        std::fs::create_dir_all(&running).unwrap();
        let folder = home.path().join("app");
        std::fs::create_dir_all(&folder).unwrap();
        // A process in its own session, as a shell in a terminal is, though
        // without a terminal: `ps` gives no foreground group then.
        let mut alive = std::process::Command::new("sleep")
            .arg("30")
            .current_dir(&folder)
            .spawn()
            .unwrap();
        std::fs::write(
            running.join(ID),
            format!("{}\n{}\n1000\n-\n", alive.id(), folder.display()),
        )
        .unwrap();
        let ended = ID.replace('0', "9");
        std::fs::write(
            running.join(&ended),
            format!("999999\n{}\n1000\n-\n", folder.display()),
        )
        .unwrap();
        // One `zed-term` keeps, with its lock beside it.
        let kept_folder = home.path().join(".cache/zed-term/kept");
        std::fs::create_dir_all(&kept_folder).unwrap();
        let kept = ID.replace('0', "7");
        std::fs::write(
            kept_folder.join(&kept),
            format!(
                "{}\n{}\n1000\nkeeper\n1\n/bin/zed-term\n2\n/tmp/socket\n",
                alive.id(),
                folder.display()
            ),
        )
        .unwrap();
        std::fs::write(kept_folder.join(format!("{kept}.lock")), "").unwrap();
        // What zed-term wrote about its programs; a tab in a message would
        // split the line.
        let status_folder = home.path().join(".cache/zed-term/status");
        std::fs::create_dir_all(&status_folder).unwrap();
        std::fs::write(
            status_folder.join(&kept),
            "state=done\nkind=\nprogress=\napp=\nsince=1700000000\nran=30\ncommand=make test\nmsg=all\tgreen\n",
        )
        .unwrap();
        let output = std::process::Command::new("sh")
            .arg("-c")
            .arg(READ_SH)
            .env("HOME", home.path())
            .output()
            .unwrap();
        alive.kill().ok();
        alive.wait().ok();
        let output = String::from_utf8_lossy(&output.stdout);
        let terminals = parse(&output, None).unwrap();
        assert!(terminals.contains_key(ID), "{output}");
        assert!(!terminals[ID].background);
        assert!(terminals[&kept].background, "{output}");
        assert_eq!(terminals[&kept].job_id, kept);
        assert!(output.contains(&format!("term\t{kept}\t{}\tkeeper\t1000\t2\t", alive.id())), "{output}");
        assert_eq!(terminals.len(), 2, "{output}");
        assert!(!terminals.contains_key(&ended));
        assert!(!running.join(&ended).exists());
        assert_eq!(terminals[ID].cwd, folder);
        assert_eq!(
            terminals[&kept]
                .reported
                .as_ref()
                .and_then(|reported| reported.activity.as_deref()),
            Some("all green"),
            "{output}"
        );
        assert_eq!(terminals[&kept].job.as_ref().and_then(|job| job.state.as_deref()), Some("done"));
    }

    /// `zed-term` keeps Claude and pi sessions too, with records beside the
    /// terminals'. The script starts no program for those, and still drops
    /// the record of one whose process ended, as the count of the tabs that
    /// show a session reads it. On 2026-11-18 the devbox had 2 terminals
    /// and 18 Claude sessions there, and every read ran `sed` and `ps` for
    /// all 20 (341 processes every 2.5 s for each connected Mac).
    #[test]
    #[allow(
        clippy::disallowed_methods,
        reason = "the script reads a real process, which the test starts and waits for"
    )]
    fn the_script_passes_over_the_sessions_zed_term_keeps() {
        use std::os::unix::fs::PermissionsExt as _;
        let home = tempfile::tempdir().unwrap();
        let kept = home.path().join(".cache/zed-term/kept");
        std::fs::create_dir_all(&kept).unwrap();
        let folder = home.path().join("app");
        std::fs::create_dir_all(&folder).unwrap();
        let mut alive = std::process::Command::new("sleep")
            .arg("30")
            .current_dir(&folder)
            .spawn()
            .unwrap();
        let record = |name: &str, pid: u32| {
            std::fs::write(
                kept.join(name),
                format!(
                    "{pid}\n{}\n1000\nkeeper\n1\n/bin/zed-term\n2\n/tmp/socket\n",
                    folder.display()
                ),
            )
            .unwrap();
        };
        record(ID, alive.id());
        record("claude-0ff81bc2", alive.id());
        record(&format!("pi-{ID}"), alive.id());
        record("claude-8b67faad", 999999);
        // A stand-in for `ps` that notes what each run asks for and goes on
        // to the real one.
        let stand_ins = tempfile::tempdir().unwrap();
        let started = stand_ins.path().join("started");
        let path = std::env::var_os("PATH").unwrap();
        let ps = std::env::split_paths(&path)
            .map(|folder| folder.join("ps"))
            .find(|ps| ps.is_file())
            .unwrap();
        let stand_in = stand_ins.path().join("ps");
        std::fs::write(
            &stand_in,
            format!(
                "#!/bin/sh\necho \"$*\" >> '{}'\nexec '{}' \"$@\"\n",
                started.display(),
                ps.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&stand_in, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut folders = vec![stand_ins.path().to_path_buf()];
        folders.extend(std::env::split_paths(&path));
        let output = std::process::Command::new("sh")
            .arg("-c")
            .arg(READ_SH)
            .env("HOME", home.path())
            .env("PATH", std::env::join_paths(folders).unwrap())
            .output()
            .unwrap();
        alive.kill().ok();
        alive.wait().ok();
        let output = String::from_utf8_lossy(&output.stdout);
        let terminals = parse(&output, None).unwrap();
        assert_eq!(terminals.len(), 1, "{output}");
        assert!(output.contains(&format!("term\t{ID}\t{}\tkeeper\t1000\t2\t", alive.id())), "{output}");
        assert_eq!(output.matches("term\t").count(), 1, "{output}");
        // One question for the terminal's front process. Run from a
        // terminal, as in a tab of Zed, the terminal's process has one, and
        // the script asks `ps` once more for its command, so only the first
        // question counts (before 2026-11-19 the test counted every run of
        // `ps`, and failed there).
        let asked = std::fs::read_to_string(&started).unwrap();
        assert_eq!(
            asked.lines().filter(|line| line.contains("tpgid=")).count(),
            1,
            "{asked}"
        );
        assert!(kept.join("claude-0ff81bc2").exists());
        assert!(kept.join(format!("pi-{ID}")).exists());
        assert!(!kept.join("claude-8b67faad").exists());
    }
}
