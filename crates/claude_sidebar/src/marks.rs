//! The marks you give the sessions and folders of an SSH host: hidden,
//! pinned, the session a fork came from, the file you last looked at in a
//! session and the turn of it you last saw, and when each Mac's Zed was
//! last used. They are kept on the host, one
//! line each in `~/.cache/zed-claude/marks/marks.tsv`, so that every Mac
//! shows the same; a short script there changes one line at a time under a
//! lock, as two Macs can change marks at once, and a host may have no tool
//! that edits JSON.

use anyhow::{Context as _, Result};
use collections::{HashMap, HashSet};
use gpui::{AsyncApp, WeakEntity};
use std::path::PathBuf;
use workspace::Workspace;

/// The folder of the file, which Zed's server watches for marks another Mac
/// changes.
pub(crate) const FOLDER: &str = "~/.cache/zed-claude/marks";

/// The marks of the sessions and folders of one host, or the union of every
/// host's and this machine's, which the sidebar shows.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Marks {
    pub(crate) hidden_sessions: HashSet<String>,
    pub(crate) pinned_sessions: HashSet<String>,
    pub(crate) hidden_projects: HashSet<PathBuf>,
    pub(crate) pinned_projects: HashSet<PathBuf>,
    /// Sessions started with "Fork Session".
    pub(crate) forks: HashSet<String>,
    /// The session each fork was forked from, where known.
    pub(crate) forked_from: HashMap<String, String>,
    pub(crate) session_files: HashMap<String, PathBuf>,
    /// The turn of each session you last saw, by when its status last
    /// changed as the host's records say (milliseconds since 1970), which
    /// every Mac reads the same.
    pub(crate) seen: HashMap<String, u64>,
    /// When the Zed windows of each Mac last got a key press, a click or a
    /// scroll, by the name that Mac's Zed gave itself and by its own clock
    /// (milliseconds since 1970). A Mac tells it while it is in use, and
    /// the others then leave the sound and the pop-up of this host's
    /// sessions to it (`ClaudeSidebar::used_on_another_mac`).
    pub(crate) used: HashMap<String, u64>,
}

/// One mark, as a line of the file.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Mark {
    HiddenSession(String),
    PinnedSession(String),
    HiddenProject(PathBuf),
    PinnedProject(PathBuf),
    Fork {
        fork: String,
        original: Option<String>,
    },
    File {
        session: String,
        path: PathBuf,
    },
    Seen {
        session: String,
        turn: u64,
    },
    Used {
        mac: String,
        at: u64,
    },
}

impl Mark {
    /// The kind, the key a newer line of the same kind replaces, and the
    /// value.
    fn fields(&self) -> (&'static str, String, String) {
        let path = |path: &PathBuf| path.to_string_lossy().into_owned();
        match self {
            Mark::HiddenSession(id) => ("hidden", id.clone(), String::new()),
            Mark::PinnedSession(id) => ("pinned", id.clone(), String::new()),
            Mark::HiddenProject(folder) => ("hidden-folder", path(folder), String::new()),
            Mark::PinnedProject(folder) => ("pinned-folder", path(folder), String::new()),
            Mark::Fork { fork, original } => {
                ("fork", fork.clone(), original.clone().unwrap_or_default())
            }
            Mark::File { session, path: file } => ("file", session.clone(), path(file)),
            Mark::Seen { session, turn } => ("seen", session.clone(), turn.to_string()),
            Mark::Used { mac, at } => ("used", mac.clone(), at.to_string()),
        }
    }

    /// The line of the mark; none for one that holds a tab or a line break,
    /// which would break the file.
    fn line(&self) -> Option<String> {
        let (kind, key, value) = self.fields();
        let bad = |text: &str| text.is_empty() || text.contains(['\t', '\n', '\r', '\0']);
        if bad(&key) || (!value.is_empty() && bad(&value)) {
            return None;
        }
        Some(if value.is_empty() {
            format!("{kind}\t{key}")
        } else {
            format!("{kind}\t{key}\t{value}")
        })
    }
}

impl Marks {
    /// The marks of the file's text; lines it doesn't know, as from a newer
    /// Zed, are left out.
    pub(crate) fn parse(text: &str) -> Self {
        let mut marks = Marks::default();
        for line in text.lines() {
            let mut fields = line.splitn(3, '\t');
            let (Some(kind), Some(key)) = (fields.next(), fields.next()) else {
                continue;
            };
            let value = fields.next().unwrap_or_default();
            let key = key.to_string();
            let mark = match kind {
                "hidden" => Mark::HiddenSession(key),
                "pinned" => Mark::PinnedSession(key),
                "hidden-folder" => Mark::HiddenProject(key.into()),
                "pinned-folder" => Mark::PinnedProject(key.into()),
                "fork" => Mark::Fork {
                    fork: key,
                    original: (!value.is_empty()).then(|| value.to_string()),
                },
                "file" if !value.is_empty() => Mark::File {
                    session: key,
                    path: value.into(),
                },
                "seen" => match value.parse() {
                    Ok(turn) => Mark::Seen { session: key, turn },
                    Err(_) => continue,
                },
                "used" => match value.parse() {
                    Ok(at) => Mark::Used { mac: key, at },
                    Err(_) => continue,
                },
                _ => continue,
            };
            marks.insert(mark);
        }
        marks
    }

    pub(crate) fn insert(&mut self, mark: Mark) {
        match mark {
            Mark::HiddenSession(id) => {
                self.hidden_sessions.insert(id);
            }
            Mark::PinnedSession(id) => {
                self.pinned_sessions.insert(id);
            }
            Mark::HiddenProject(folder) => {
                self.hidden_projects.insert(folder);
            }
            Mark::PinnedProject(folder) => {
                self.pinned_projects.insert(folder);
            }
            Mark::Fork { fork, original } => {
                if let Some(original) = original {
                    self.forked_from.insert(fork.clone(), original);
                }
                self.forks.insert(fork);
            }
            Mark::File { session, path } => {
                self.session_files.insert(session, path);
            }
            Mark::Seen { session, turn } => {
                let seen = self.seen.entry(session).or_default();
                *seen = (*seen).max(turn);
            }
            Mark::Used { mac, at } => {
                let used = self.used.entry(mac).or_default();
                *used = (*used).max(at);
            }
        }
    }

    pub(crate) fn remove(&mut self, mark: &Mark) {
        match mark {
            Mark::HiddenSession(id) => {
                self.hidden_sessions.remove(id);
            }
            Mark::PinnedSession(id) => {
                self.pinned_sessions.remove(id);
            }
            Mark::HiddenProject(folder) => {
                self.hidden_projects.remove(folder);
            }
            Mark::PinnedProject(folder) => {
                self.pinned_projects.remove(folder);
            }
            Mark::Fork { fork, .. } => {
                self.forks.remove(fork);
                self.forked_from.remove(fork);
            }
            Mark::File { session, .. } => {
                self.session_files.remove(session);
            }
            Mark::Seen { session, .. } => {
                self.seen.remove(session);
            }
            Mark::Used { mac, .. } => {
                self.used.remove(mac);
            }
        }
    }

    /// Every mark, one by one.
    pub(crate) fn marks(&self) -> Vec<Mark> {
        let mut marks = Vec::new();
        marks.extend(self.hidden_sessions.iter().cloned().map(Mark::HiddenSession));
        marks.extend(self.pinned_sessions.iter().cloned().map(Mark::PinnedSession));
        marks.extend(self.hidden_projects.iter().cloned().map(Mark::HiddenProject));
        marks.extend(self.pinned_projects.iter().cloned().map(Mark::PinnedProject));
        marks.extend(self.forks.iter().map(|fork| Mark::Fork {
            fork: fork.clone(),
            original: self.forked_from.get(fork).cloned(),
        }));
        marks.extend(self.session_files.iter().map(|(session, path)| Mark::File {
            session: session.clone(),
            path: path.clone(),
        }));
        marks.extend(self.seen.iter().map(|(session, turn)| Mark::Seen {
            session: session.clone(),
            turn: *turn,
        }));
        marks.extend(self.used.iter().map(|(mac, at)| Mark::Used {
            mac: mac.clone(),
            at: *at,
        }));
        marks
    }

    pub(crate) fn extend(&mut self, other: &Marks) {
        for mark in other.marks() {
            self.insert(mark);
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        *self == Marks::default()
    }

    /// The forks, with the sessions they were forked from, as the session
    /// store takes them.
    pub(crate) fn fork_originals(&self) -> HashMap<String, Option<String>> {
        self.forks
            .iter()
            .map(|id| (id.clone(), self.forked_from.get(id).cloned()))
            .collect()
    }
}

/// `MARKS_SH read`, or `set <kind> <key> [<value>]`, `unset <kind> <key>`,
/// or `merge` with lines on its input, each kept only where the file has no
/// line of its kind and key yet. A lock a Zed that was killed left behind
/// goes after a minute.
const MARKS_SH: &str = r#"op=$1
dir=$HOME/.cache/zed-claude/marks
file=$dir/marks.tsv
mkdir -p "$dir" || exit 1
if [ "$op" = read ]; then
  cat "$file" 2>/dev/null
  exit 0
fi
lock=$dir/lock
tries=0
until mkdir "$lock" 2>/dev/null; do
  if [ -n "$(find "$lock" -maxdepth 0 -mmin +1 2>/dev/null)" ]; then
    rmdir "$lock" 2>/dev/null
    continue
  fi
  tries=$((tries + 1))
  [ "$tries" -lt 100 ] || { echo "the marks file stays locked" >&2; exit 1; }
  sleep 0.1
done
trap 'rmdir "$lock" 2>/dev/null' EXIT
touch "$file" || exit 1
tmp=$file.$$
case $op in
  set | unset)
    KIND=$2 KEY=$3 awk -F '\t' '!($1 == ENVIRON["KIND"] && $2 == ENVIRON["KEY"])' "$file" > "$tmp" || exit 1
    if [ "$op" = set ]; then
      if [ -n "$4" ]; then
        printf '%s\t%s\t%s\n' "$2" "$3" "$4"
      else
        printf '%s\t%s\n' "$2" "$3"
      fi >> "$tmp"
    fi
    ;;
  merge)
    awk -F '\t' 'NR == FNR { have[$1 FS $2] = 1; print; next }
      NF >= 2 && !(($1 FS $2) in have) { have[$1 FS $2] = 1; print }' "$file" - > "$tmp" || exit 1
    ;;
  *)
    echo "unknown op $op" >&2
    exit 1
    ;;
esac
mv "$tmp" "$file"
echo done
"#;

/// The marks on the host of `workspace`.
pub(crate) async fn read(workspace: &WeakEntity<Workspace>, cx: &mut AsyncApp) -> Result<Marks> {
    let output = crate::remote::run(workspace, "sh", &["-c", MARKS_SH, "sh", "read"], None, cx)
        .await
        .context("reading the marks on the host")?;
    Ok(Marks::parse(&String::from_utf8_lossy(&output)))
}

/// Puts `mark` on the host of `workspace`, in place of the one of its kind
/// for the same session or folder; with `remove`, takes that one away.
pub(crate) async fn write(
    workspace: &WeakEntity<Workspace>,
    mark: &Mark,
    remove: bool,
    cx: &mut AsyncApp,
) -> Result<()> {
    mark.line()
        .with_context(|| format!("a mark can't hold a tab or a line break: {mark:?}"))?;
    let (kind, key, value) = mark.fields();
    let op = if remove { "unset" } else { "set" };
    let output = crate::remote::run(
        workspace,
        "sh",
        &["-c", MARKS_SH, "sh", op, kind, &key, &value],
        None,
        cx,
    )
    .await
    .context("changing a mark on the host")?;
    finished(&output)
}

/// Adds `marks` to those on the host of `workspace`, where it has none of
/// the same kind for the same session or folder.
pub(crate) async fn merge(
    workspace: &WeakEntity<Workspace>,
    marks: &Marks,
    cx: &mut AsyncApp,
) -> Result<()> {
    let mut lines: Vec<String> = marks.marks().iter().filter_map(Mark::line).collect();
    lines.sort();
    let input = lines.join("\n") + "\n";
    let output = crate::remote::run(
        workspace,
        "sh",
        &["-c", MARKS_SH, "sh", "merge"],
        Some(&input),
        cx,
    )
    .await
    .context("putting this Mac's marks on the host")?;
    finished(&output)
}

/// The host's shell can print lines first, from its startup files.
fn finished(output: &[u8]) -> Result<()> {
    let said = String::from_utf8_lossy(output);
    anyhow::ensure!(
        said.lines().map(str::trim).rfind(|line| !line.is_empty()) == Some("done"),
        "the marks script printed {said:?}"
    );
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    /// Runs the script here with `home` as the home folder.
    fn run(home: &std::path::Path, args: &[&str], input: &str) -> String {
        use futures::AsyncWriteExt as _;
        let output = futures::executor::block_on(async {
            let mut child = util::command::new_command("sh")
                .arg("-c")
                .arg(MARKS_SH)
                .arg("sh")
                .args(args)
                .env("HOME", home)
                .stdin(util::command::Stdio::piped())
                .stdout(util::command::Stdio::piped())
                .spawn()
                .unwrap();
            let mut stdin = child.stdin.take().unwrap();
            stdin.write_all(input.as_bytes()).await.unwrap();
            drop(stdin);
            child.output().await.unwrap()
        });
        String::from_utf8(output.stdout).unwrap()
    }

    fn set(home: &std::path::Path, mark: &Mark) {
        let (kind, key, value) = mark.fields();
        assert_eq!(run(home, &["set", kind, &key, &value], ""), "done\n");
    }

    #[test]
    fn marks_change_one_line_at_a_time_on_the_host() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        assert_eq!(Marks::parse(&run(home, &["read"], "")), Marks::default());
        set(home, &Mark::HiddenSession("a1".into()));
        set(home, &Mark::PinnedProject("/home/u/my project".into()));
        set(home, &Mark::Seen { session: "a1".into(), turn: 5 });
        set(home, &Mark::Seen { session: "a1".into(), turn: 7 });
        set(home, &Mark::File { session: "a1".into(), path: "/w/src/main.rs".into() });
        set(home, &Mark::Fork { fork: "f1".into(), original: Some("a1".into()) });
        set(home, &Mark::Used { mac: "mini".into(), at: 100 });
        set(home, &Mark::Used { mac: "macbook".into(), at: 130 });
        set(home, &Mark::Used { mac: "mini".into(), at: 160 });
        let marks = Marks::parse(&run(home, &["read"], ""));
        assert!(marks.hidden_sessions.contains("a1"));
        assert!(marks.pinned_projects.contains(&PathBuf::from("/home/u/my project")));
        assert_eq!(marks.seen.get("a1"), Some(&7));
        assert_eq!(marks.session_files.get("a1"), Some(&PathBuf::from("/w/src/main.rs")));
        assert_eq!(marks.forked_from.get("f1").map(String::as_str), Some("a1"));
        // Each Mac has its own line, which its next word replaces.
        assert_eq!(marks.used.get("mini"), Some(&160));
        assert_eq!(marks.used.get("macbook"), Some(&130));
        // The newer seen turn replaced the line of the older one.
        let text = std::fs::read_to_string(home.join(".cache/zed-claude/marks/marks.tsv")).unwrap();
        assert_eq!(text.lines().filter(|line| line.starts_with("seen\t")).count(), 1);
        assert_eq!(text.lines().filter(|line| line.starts_with("used\t")).count(), 2);

        assert_eq!(run(home, &["unset", "hidden", "a1"], ""), "done\n");
        let marks = Marks::parse(&run(home, &["read"], ""));
        assert!(!marks.hidden_sessions.contains("a1"));
        assert!(marks.pinned_projects.contains(&PathBuf::from("/home/u/my project")));

        // A merge keeps what the host has and adds the rest.
        assert_eq!(run(home, &["merge"], "file\ta1\t/elsewhere\npinned\tb2\n"), "done\n");
        let marks = Marks::parse(&run(home, &["read"], ""));
        assert_eq!(marks.session_files.get("a1"), Some(&PathBuf::from("/w/src/main.rs")));
        assert!(marks.pinned_sessions.contains("b2"));
        assert!(!home.join(".cache/zed-claude/marks/lock").exists());
    }

    #[test]
    fn two_macs_changing_marks_at_once_keep_both() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path().to_path_buf();
        let writers: Vec<_> = (0..8)
            .map(|n| {
                let home = home.clone();
                std::thread::spawn(move || set(&home, &Mark::HiddenSession(format!("s{n}"))))
            })
            .collect();
        for writer in writers {
            writer.join().unwrap();
        }
        let marks = Marks::parse(&run(&home, &["read"], ""));
        assert_eq!(marks.hidden_sessions.len(), 8);
    }

    #[test]
    fn a_mark_with_a_line_break_isnt_written() {
        assert!(Mark::HiddenProject("/a\nb".into()).line().is_none());
        assert!(Mark::File { session: "a".into(), path: "/a\tb".into() }.line().is_none());
        assert_eq!(
            Mark::Fork { fork: "f".into(), original: None }.line().as_deref(),
            Some("fork\tf")
        );
        let marks = Marks::parse("hidden\tx\nnewer-kind\ty\nseen\tz\tnot a number\nfile\tw\n");
        assert_eq!(marks.hidden_sessions.len(), 1);
        assert!(marks.seen.is_empty() && marks.session_files.is_empty());
    }
}
