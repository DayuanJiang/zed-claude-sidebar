//! The keeper of a plain Claude and the hooks of its turns, as the program
//! itself: each test runs `zed-term` in a home folder of its own, with a
//! launcher that stands in for the sidebar's and for Claude. What needs a
//! tab's terminal is checked by hand, see `DESIGN.md` of the sidebar.

#![allow(
    clippy::disallowed_methods,
    reason = "the tests run the program they test, and wait for it"
)]

use std::fs;
use std::io::Write as _;
use std::os::unix::fs::PermissionsExt as _;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const SESSION: &str = "0b4f9c1e-2d7a-4e7b-9c3a-6f1d2e3a4b5c";
const OTHER: &str = "7a1c2d3e-4f50-4a6b-8c7d-9e0f1a2b3c4d";
const THIRD: &str = "3c2b1a09-8f7e-4d6c-b5a4-392817161514";
const NAME: &str = "claude-00000000-0000-4000-8000-000000000001";

/// Registers the session it is started for as Claude does, notes what it
/// was started with in `starts`, and runs until a signal Claude would end
/// on (after the seconds in `stop-delay`), or until `exit` names a code to
/// end with. It notes in `overlaps` when another Claude has its session,
/// and starts what `below.sh` holds as the session's own programs.
const LAUNCHER: &str = r#"sessions=${CLAUDE_CONFIG_DIR:-$HOME/.claude}/sessions
mkdir -p "$sessions"
grep -l -s "\"sessionId\":\"$2\"" "$sessions"/*.json >> "$HOME/overlaps"
[ -s "$HOME/overlaps" ] || rm -f "$HOME/overlaps"
status=$(cat "$HOME/status" 2>/dev/null || echo idle)
printf '{"sessionId":"%s","status":"%s","statusUpdatedAt":1,"kind":"interactive","entrypoint":"cli","startedAt":%s000}' \
  "$2" "$status" "$(date +%s)" > "$sessions/$$.tmp"
mv "$sessions/$$.tmp" "$sessions/$$.json"
echo "$*" >> "$HOME/starts"
ended() {
  sleep "$(cat "$HOME/stop-delay" 2>/dev/null || echo 0)"
  rm -f "$sessions/$$.json"
  exit "$1"
}
trap 'ended 129' HUP
trap 'ended 143' TERM
[ -f "$HOME/below.sh" ] && sh "$HOME/below.sh" "$sessions" &
while :; do
  if [ -f "$HOME/exit" ]; then
    rm -f "$sessions/$$.json"
    exit "$(cat "$HOME/exit")"
  fi
  sleep 0.1
done
"#;

/// What Claude Code does once its "turn on Code Mode" dialog is answered:
/// the program the launcher became stays, and runs Claude as its child,
/// which registers under its own pid.
const PARENT: &str = r#"trap 'exit 129' HUP
trap 'exit 143' TERM
sh "$HOME/launch.sh" "$@" &
wait $!
exit $?
"#;

/// What a session starts below its Claude: a `claude -p`, and under it a
/// Claude in a terminal, as a tool call can run one. Both are newer than the session's Claude and show `OTHER`.
const BELOW: &str = r#"sessions=$1
register() {
  printf '{"sessionId":"7a1c2d3e-4f50-4a6b-8c7d-9e0f1a2b3c4d","status":"busy","statusUpdatedAt":9,"kind":"interactive","entrypoint":"%s","startedAt":%s000}' \
    "$1" "$(($(date +%s) + 5))" > "$sessions/$2.json"
}
register sdk-cli $$
sh -c 'entry=$(cat "$1/$PPID.json"); printf "%s" "$entry" | sed "s/sdk-cli/cli/" > "$1/$$.json"; sleep 60; :' deeper "$sessions"
:
"#;

struct Home {
    folder: PathBuf,
    /// The keeper's name.
    name: String,
    /// The launcher's file in `folder`.
    launcher: &'static str,
    /// What the keeper `keep` starts gets in its environment.
    environment: Vec<(&'static str, String)>,
    keeper: Option<Child>,
}

impl Home {
    fn new(name: &str) -> Home {
        // A short path: the keeper's socket is below it, and the temporary
        // folder of macOS alone is half of what a socket's path may have.
        let folder = PathBuf::from(format!("/tmp/zt-{}-{name}", std::process::id()));
        fs::create_dir_all(&folder).unwrap();
        fs::write(folder.join("launch.sh"), LAUNCHER).unwrap();
        Home {
            folder,
            name: NAME.to_string(),
            launcher: "launch.sh",
            environment: Vec::new(),
            keeper: None,
        }
    }

    /// A tab for `session`, as one Zed opens again by itself; it stays
    /// while its stdin does.
    fn tab(&self, session: &str) -> Command {
        self.tab_as("reopen", session)
    }

    /// A tab that asks for `session` in `mode`.
    fn tab_as(&self, mode: &str, session: &str) -> Command {
        let launcher = self.folder.join(self.launcher);
        let mut tab = self.command(&[
            "claude", mode, session, "--install", "zed", "--process", "1", "--tab", "tab-1",
            "--launcher", launcher.to_str().unwrap(),
        ]);
        tab.stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null());
        tab
    }

    /// Has Claude say in its registry file that it shows `session`.
    fn register(&self, session: &str) {
        let registry = self
            .folder
            .join(".claude/sessions")
            .join(format!("{}.json", self.state("pid")));
        fs::write(
            registry,
            format!(r#"{{"sessionId":"{session}","status":"idle","statusUpdatedAt":3}}"#),
        )
        .unwrap();
    }

    /// Puts a `claude` first on the PATH of what this home runs.
    fn model(&self, script: &str) {
        let bin = self.folder.join("bin");
        fs::create_dir_all(&bin).unwrap();
        fs::write(bin.join("claude"), script).unwrap();
        fs::set_permissions(bin.join("claude"), fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// Runs the hook `event` with `input`, and gives what it printed and
    /// how it ended.
    fn hook(&self, event: &str, input: &str) -> (String, Option<i32>) {
        let mut hook = self
            .command(&["turn", event])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        hook.stdin.take().unwrap().write_all(input.as_bytes()).unwrap();
        let output = hook.wait_with_output().unwrap();
        let printed = [output.stdout, output.stderr].concat();
        (String::from_utf8(printed).unwrap(), output.status.code())
    }

    /// The session's turn file.
    fn turn(&self) -> serde_json::Value {
        let path = self.folder.join(".cache/zed-claude/turns").join(SESSION);
        serde_json::from_str(&fs::read_to_string(path).unwrap_or_default())
            .unwrap_or(serde_json::Value::Null)
    }

    /// Says that the host booted `ago`, as boot `id`.
    fn boot(&self, id: &str, ago: Duration) {
        let path = self.folder.join(".cache/zed-term/boot-id");
        fs::write(&path, format!("{id}\n")).unwrap();
        let file = fs::File::options().write(true).open(path).unwrap();
        file.set_modified(std::time::SystemTime::now() - ago).unwrap();
    }

    fn command(&self, arguments: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_zed-term"));
        command
            .args(arguments)
            .current_dir(&self.folder)
            .env("HOME", &self.folder)
            .env(
                "PATH",
                format!("{}/bin:/usr/bin:/bin", self.folder.display()),
            )
            .env_remove("CLAUDE_CONFIG_DIR")
            .env_remove("SSH_AUTH_SOCK")
            .env_remove("ZED_CLAUDE_KEEP_UNWATCHED")
            .stdin(Stdio::null());
        command
    }

    /// What `zed-term <arguments>` prints.
    fn run(&self, arguments: &[&str]) -> String {
        let output = self.command(arguments).output().unwrap();
        assert!(
            output.status.success(),
            "zed-term {arguments:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap().trim().to_string()
    }

    /// Starts the keeper `NAME` for `SESSION`, with `flags` and what the
    /// launcher gets, and waits until its Claude registered.
    fn keep(&mut self, flags: &[&str], program: &[&str]) {
        let launcher = self.folder.join(self.launcher);
        let folder = self.folder.display().to_string();
        let mut arguments = vec!["keep", NAME, &folder, "80", "24", "0", "0"];
        arguments.extend(["--kind", "claude-plain", "--session", SESSION]);
        arguments.extend(["--launcher", launcher.to_str().unwrap()]);
        arguments.extend(flags);
        arguments.push("--");
        arguments.extend(program);
        let log = fs::File::create(self.folder.join("keeper.log")).unwrap();
        let environment = self.environment.iter().map(|(key, value)| (*key, value.as_str()));
        let keeper = self
            .command(&arguments)
            .envs(environment)
            .stderr(log)
            .spawn()
            .unwrap();
        self.keeper = Some(keeper);
        self.wait("Claude to register", || {
            self.state("pid") != "0" && self.state("status") == "idle"
        });
    }

    fn state_path(&self) -> PathBuf {
        self.folder.join(".cache/zed-term/claude").join(&self.name)
    }

    /// The value of `key` in the state file, empty without the file.
    fn state(&self, key: &str) -> String {
        fs::read_to_string(self.state_path())
            .unwrap_or_default()
            .lines()
            .find_map(|line| line.strip_prefix(&format!("{key}=")).map(str::to_string))
            .unwrap_or_default()
    }

    /// Whether a process runs.
    fn runs(&self, pid: &str) -> bool {
        let pid: i32 = pid.parse().unwrap();
        // SAFETY: signal 0 only checks whether the process exists.
        pid > 0 && unsafe { libc::kill(pid, 0) == 0 }
    }

    /// Makes the state file as old as one written `age` ago.
    fn age_state(&self, age: Duration) {
        let file = fs::File::options().write(true).open(self.state_path()).unwrap();
        file.set_modified(std::time::SystemTime::now() - age).unwrap();
    }

    fn starts(&self) -> Vec<String> {
        fs::read_to_string(self.folder.join("starts"))
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    fn wait(&self, what: &str, mut holds: impl FnMut() -> bool) -> Duration {
        let began = Instant::now();
        while !holds() {
            assert!(
                began.elapsed() < Duration::from_secs(20),
                "{what} didn't come; the keeper logged:\n{}",
                fs::read_to_string(self.folder.join("keeper.log")).unwrap_or_default()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        began.elapsed()
    }

    /// Waits for the keeper this test started to end.
    fn keeper_ends(&mut self) -> Duration {
        let mut keeper = self.keeper.take().unwrap();
        let began = Instant::now();
        loop {
            if keeper.try_wait().unwrap().is_some() {
                return began.elapsed();
            }
            assert!(began.elapsed() < Duration::from_secs(20), "the keeper didn't end");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        // Claude's stand-in ends with the hangup of the keeper's PTY.
        let keeper = self.state("keeper").parse::<i32>().ok();
        if let Some(mut child) = self.keeper.take() {
            child.kill().ok();
            child.wait().ok();
        } else if let Some(keeper) = keeper.filter(|pid| *pid > 0) {
            // SAFETY: ends a keeper this test started.
            unsafe { libc::kill(keeper, libc::SIGKILL) };
        }
        fs::remove_dir_all(&self.folder).ok();
    }
}

fn signal(pid: &str, signal: i32) {
    let pid: i32 = pid.parse().unwrap();
    assert!(pid > 0);
    // SAFETY: signals a process this test started.
    unsafe { libc::kill(pid, signal) };
}

#[test]
fn a_stop_holds_its_conditions_against_claude_and_takes_the_state_file() {
    let mut home = Home::new("stop");
    home.keep(&[], &["new", SESSION]);
    assert_eq!(home.state("session"), SESSION);
    assert_eq!(home.state("mode"), "new");
    assert_eq!(home.state("tabs"), "0");
    assert_eq!(home.state("folder"), home.folder.display().to_string());
    assert_eq!(home.starts(), [format!("new {SESSION}")]);
    let environment = home.state_path().with_extension("env");
    fs::write(&environment, "export A=1\n").unwrap();

    assert_eq!(home.run(&["stop", NAME, "--session", OTHER]), "moved");
    // Claude works: its registry file says so.
    let registry = home
        .folder
        .join(".claude/sessions")
        .join(format!("{}.json", home.state("pid")));
    fs::write(
        &registry,
        format!(r#"{{"sessionId":"{SESSION}","status":"busy","statusUpdatedAt":2}}"#),
    )
    .unwrap();
    assert_eq!(home.run(&["stop", NAME, "--session", SESSION, "--idle"]), "busy");
    let followed = home.wait("the state file to follow", || home.state("status") == "busy");
    assert!(followed < Duration::from_millis(1500), "followed after {followed:?}");
    assert_eq!(home.state("since"), "2");
    // `/clear`: another session, which the keeper tells at once.
    fs::write(
        &registry,
        format!(r#"{{"sessionId":"{OTHER}","status":"idle","statusUpdatedAt":3}}"#),
    )
    .unwrap();
    assert_eq!(home.run(&["stop", NAME, "--session", SESSION]), "moved");
    assert_eq!(home.state("session"), OTHER);

    assert!(home.state_path().exists());
    assert_eq!(
        home.run(&["stop", NAME, "--session", OTHER, "--idle", "--tabs", ""]),
        "stopped"
    );
    // The files went before the stop was answered.
    assert!(!home.state_path().exists());
    assert!(!environment.exists());
    home.keeper_ends();
    assert_eq!(home.run(&["stop", NAME]), "gone");
}

/// Claude's registry file as the launcher's stand-in writes it.
fn registry_text(session: &str, status: &str) -> String {
    format!(
        r#"{{"sessionId":"{session}","status":"{status}","statusUpdatedAt":2,"kind":"interactive","entrypoint":"cli"}}"#
    )
}

#[test]
fn claude_that_runs_as_a_child_of_the_program_is_followed() {
    let mut home = Home::new("child");
    fs::write(home.folder.join("parent.sh"), PARENT).unwrap();
    fs::write(home.folder.join("launch-parent.sh"), "exec sh \"$HOME/parent.sh\" \"$@\"\n").unwrap();
    // The session starts Claudes of its own below the one that runs it.
    fs::write(home.folder.join("below.sh"), BELOW).unwrap();
    home.launcher = "launch-parent.sh";
    home.keep(&[], &["new", SESSION]);

    // The state file names the child, which has the registry file; the
    // record names the program the keeper started, its parent.
    let claude = home.state("pid");
    let record = fs::read_to_string(home.folder.join(".cache/zed-term/kept").join(NAME)).unwrap();
    let program = record.lines().next().unwrap().to_string();
    assert_ne!(claude, program);
    let parent = Command::new("ps").args(["-o", "ppid=", "-p", &claude]).output().unwrap();
    assert_eq!(String::from_utf8(parent.stdout).unwrap().trim(), program);
    let sessions = home.folder.join(".claude/sessions");
    assert!(sessions.join(format!("{claude}.json")).exists());
    assert!(!sessions.join(format!("{program}.json")).exists());
    assert_eq!(home.state("session"), SESSION);

    // The newer Claudes two and three levels below the program, one of
    // them in a terminal, aren't the keeper's: its file stays with the
    // child through the times it reads the registry.
    home.wait("the session's own Claudes", || {
        fs::read_dir(&sessions).unwrap().count() == 3
    });
    std::thread::sleep(Duration::from_millis(2200));
    assert_eq!(home.state("pid"), claude);
    assert_eq!(home.state("session"), SESSION);
    assert_eq!(home.run(&["stop", NAME, "--session", OTHER]), "moved");

    // What the child says counts for a Stop: its work, and its session.
    let registry = sessions.join(format!("{claude}.json"));
    fs::write(&registry, registry_text(SESSION, "busy")).unwrap();
    assert_eq!(home.run(&["stop", NAME, "--session", SESSION, "--idle"]), "busy");
    assert_eq!(home.state("status"), "busy");
    fs::write(&registry, registry_text(THIRD, "idle")).unwrap();
    assert_eq!(home.run(&["stop", NAME, "--session", SESSION]), "moved");
    assert_eq!(home.state("session"), THIRD);
    assert_eq!(home.state("pid"), claude);

    // The stop goes to the program's process group, which holds the child.
    assert_eq!(home.run(&["stop", NAME, "--session", THIRD, "--idle"]), "stopped");
    assert!(!home.state_path().exists());
    home.keeper_ends();
    home.wait("Claude to end", || !home.runs(&claude));
}

#[test]
fn a_child_claude_that_is_killed_starts_again_once() {
    let mut home = Home::new("child-crash");
    fs::write(home.folder.join("parent.sh"), PARENT).unwrap();
    fs::write(home.folder.join("launch-parent.sh"), "exec sh \"$HOME/parent.sh\" \"$@\"\n").unwrap();
    home.launcher = "launch-parent.sh";
    home.keep(&[], &["new", SESSION]);
    let record = || {
        let record = fs::read_to_string(home.folder.join(".cache/zed-term/kept").join(NAME));
        record.unwrap().lines().next().unwrap().to_string()
    };
    let (claude, program) = (home.state("pid"), record());
    assert_ne!(claude, program);

    // The program turns its child's SIGKILL into the code 137, which is a
    // crash as a signal is.
    signal(&claude, libc::SIGKILL);
    home.wait("Claude to start again", || {
        let now = home.state("pid");
        now != claude && now != record() && home.state("status") == "idle"
    });
    assert_ne!(record(), program);
    assert_eq!(
        home.starts(),
        [format!("new {SESSION}"), format!("resume {SESSION} --saved-env")]
    );
    assert_eq!(home.state("tabs"), "0");

    // A second time within a minute ends the keeper.
    signal(&home.state("pid"), libc::SIGKILL);
    home.keeper_ends();
    assert!(!home.state_path().exists());
    assert_eq!(home.starts().len(), 2);
}

#[test]
fn a_tab_for_the_session_after_clear_finds_the_keeper_whose_file_is_behind() {
    let mut home = Home::new("clear");
    home.keep(&[], &["new", SESSION]);
    // The keeper reads the registry now, and next a second from now.
    let reads_now = |session: &str| {
        assert_eq!(home.run(&["stop", NAME, "--session", THIRD]), "moved");
        assert_eq!(home.state("session"), session);
    };

    // `/clear`: Claude says the new session, and the keeper's file still
    // names the one before. A tab that can't read what Claude says itself
    // (its home has the keepers' files and none of Claude's) goes by the
    // file alone, and has to ask the keeper.
    let elsewhere = home.folder.join("elsewhere");
    fs::create_dir_all(&elsewhere).unwrap();
    std::os::unix::fs::symlink(home.folder.join(".cache"), elsewhere.join(".cache")).unwrap();
    reads_now(SESSION);
    home.register(OTHER);
    let mut tab = home.tab(OTHER).env("HOME", &elsewhere).spawn().unwrap();
    assert_eq!(home.state("session"), SESSION);
    home.wait("the tab to connect", || home.state("tabs") == "1");
    assert_eq!(home.state("session"), OTHER);
    assert_eq!(tab.try_wait().unwrap(), None);
    drop(tab.stdin.take());
    assert!(tab.wait().unwrap().success());
    home.wait("the tab to go", || home.state("tabs") == "0");

    // The tab asks a moment before Claude says the new session: Claude
    // wrote its registry file just now, so the tab looks again.
    reads_now(OTHER);
    home.register(OTHER);
    let mut early = home.tab(SESSION).spawn().unwrap();
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(early.try_wait().unwrap(), None);
    assert_eq!(home.state("tabs"), "0");
    home.register(SESSION);
    home.wait("the tab to connect", || home.state("tabs") == "1");
    drop(early.stdin.take());
    assert!(early.wait().unwrap().success());

    // A session no keeper shows: the tab closes and starts nothing, at
    // once while the registry files stand still, and after it looked
    // again while one changed a moment ago.
    std::thread::sleep(Duration::from_millis(1200));
    let closes = || {
        let began = Instant::now();
        let mut tab = home.tab(THIRD).spawn().unwrap();
        drop(tab.stdin.take());
        assert!(tab.wait().unwrap().success());
        began.elapsed()
    };
    let at_once = closes();
    assert!(at_once < Duration::from_millis(700), "closed after {at_once:?}");
    home.register(SESSION);
    let looked_again = closes();
    assert!(
        looked_again > Duration::from_millis(700) && looked_again < Duration::from_millis(2600),
        "closed after {looked_again:?}"
    );
    assert_eq!(home.state("tabs"), "0");
    assert_eq!(home.starts().len(), 1);
    let log = fs::read_to_string(home.folder.join(".cache/zed-term/log/claude.log")).unwrap();
    assert!(log.contains("whose file named another session"), "{log}");
    assert!(log.contains(&format!("Reopen {THIRD}: Close after")), "{log}");
    assert_eq!(home.run(&["stop", NAME]), "stopped");
}

#[test]
fn a_keeper_no_tab_connects_to_ends_by_itself() {
    let mut home = Home::new("expire");
    home.keep(&["--expire", "2"], &["new", SESSION]);
    let ended = home.keeper_ends();
    assert!(ended < Duration::from_secs(6), "ended after {ended:?}");
    assert!(!home.state_path().exists());
    assert_eq!(home.starts().len(), 1);
}

#[test]
fn claude_that_a_signal_ended_starts_again_once() {
    let mut home = Home::new("crash");
    home.keep(&[], &["fork", SESSION, OTHER]);
    assert_eq!(home.state("source"), OTHER);
    let first = home.state("pid");
    signal(&first, libc::SIGKILL);
    home.wait("Claude to start again", || {
        home.state("pid") != first && home.state("status") == "idle"
    });
    assert_eq!(
        home.starts(),
        [
            format!("fork {SESSION} {OTHER}"),
            format!("resume {SESSION} --saved-env --fork-of {OTHER}")
        ]
    );
    assert_eq!(home.state("mode"), "resume");
    // The record says the new pid: a script deletes one whose pid is gone.
    let record = fs::read_to_string(home.folder.join(".cache/zed-term/kept").join(NAME)).unwrap();
    assert_eq!(record.lines().next().unwrap(), home.state("pid"));

    // A second time within a minute ends the keeper.
    signal(&home.state("pid"), libc::SIGKILL);
    home.keeper_ends();
    assert!(!home.state_path().exists());
    assert_eq!(home.starts().len(), 2);
}

#[test]
fn claude_that_ends_by_itself_takes_the_state_file_and_an_error_leaves_it() {
    let mut home = Home::new("exit");
    home.keep(&[], &["new", SESSION]);
    fs::write(home.folder.join("exit"), "0").unwrap();
    home.keeper_ends();
    assert!(!home.state_path().exists());

    fs::remove_file(home.folder.join("exit")).unwrap();
    home.keep(&[], &["resume", SESSION]);
    fs::write(home.folder.join("exit"), "1").unwrap();
    home.keeper_ends();
    assert_eq!(home.state("session"), SESSION);
    assert_eq!(home.state("status"), "ended");
    // In this boot, without its keeper, the file is stale: a tab that came
    // back by itself closes, and starts nothing.
    let launcher = home.folder.join("launch.sh");
    let back = ["claude", "back", SESSION, "--launcher", launcher.to_str().unwrap()];
    home.run(&back);
    assert_eq!(home.starts().len(), 2);
    // The file stays for a while, as the host may be going down, and goes
    // with the next look once it is old.
    assert!(home.state_path().exists());
    home.age_state(Duration::from_secs(16 * 60));
    home.run(&back);
    assert!(!home.state_path().exists());
    assert_eq!(home.starts().len(), 2);
}

#[test]
fn claude_that_was_told_to_end_says_so_and_the_file_goes_later() {
    let mut home = Home::new("told");
    home.keep(&[], &["new", SESSION]);
    signal(&home.state("pid"), libc::SIGTERM);
    home.wait("the state to say ended", || home.state("status") == "ended");
    assert_eq!(home.state("last"), "idle");
    std::thread::sleep(Duration::from_secs(5));
    assert_eq!(home.state("status"), "ended");
    let ended = home.keeper_ends();
    assert!(ended < Duration::from_secs(7), "ended after {ended:?}");
    assert!(!home.state_path().exists());

    // The host that goes down tells Claude to end, and kills the keeper
    // within the moments the file stays: after the boot, a tab that comes
    // back starts the session again.
    home.keep(&[], &["resume", SESSION]);
    let keeper = home.state("keeper");
    signal(&home.state("pid"), libc::SIGTERM);
    home.wait("the state to say ended", || home.state("status") == "ended");
    signal(&keeper, libc::SIGKILL);
    home.keeper_ends();
    let launcher = home.folder.join("launch.sh");
    let back = ["claude", "back", SESSION, "--launcher", launcher.to_str().unwrap()];
    home.run(&back);
    assert_eq!(home.state("keeper"), keeper);
    home.boot("the-next-boot", Duration::ZERO);
    // Idle and without a tab, the boot script leaves it down.
    assert_eq!(home.run(&["claude-recover"]), "");
    home.run(&back);
    home.wait("Claude to register", || {
        home.state("keeper") != keeper && home.state("status") == "idle"
    });
    assert_eq!(home.state("boot"), "the-next-boot");
    assert_eq!(home.state("last"), "");
    assert_eq!(home.starts().pop().unwrap(), format!("resume {SESSION} --saved-env"));
    assert_eq!(home.run(&["stop", NAME, "--session", SESSION]), "stopped");
}

#[test]
fn a_killed_keeper_leaves_its_state_file_and_another_boot_recovers_it() {
    let mut home = Home::new("down");
    home.keep(&[], &["new", SESSION]);
    let keeper = home.state("keeper");
    let boot = home.state("boot");
    assert!(!boot.is_empty());
    assert_eq!(home.state("seen"), "0");
    signal(&keeper, libc::SIGTERM);
    home.keeper_ends();
    assert_eq!(home.state("session"), SESSION);
    assert_eq!(home.state("keeper"), keeper);

    // In this boot nothing brings it back, though it worked.
    let left = fs::read_to_string(home.state_path()).unwrap();
    let worked = left.replace("status=idle", "status=busy");
    fs::write(home.state_path(), &worked).unwrap();
    assert_eq!(home.run(&["claude-recover"]), "");
    assert_eq!(home.starts().len(), 1);
    assert!(home.state_path().exists());

    // After a boot it comes back under its name, told to go on.
    home.boot("the-next-boot", Duration::ZERO);
    let recovered = format!("recovered {SESSION} {NAME} busy");
    assert_eq!(home.run(&["claude-recover"]), recovered);
    home.wait("Claude to register", || {
        home.state("status") == "idle" && home.state("boot") == "the-next-boot"
    });
    assert_eq!(
        home.starts().pop().unwrap(),
        format!("resume {SESSION} --saved-env --continue")
    );
    // It runs: a second pass leaves it alone.
    assert_eq!(home.run(&["claude-recover"]), "");
    assert_eq!(home.starts().len(), 2);
    let stop = |home: &Home| {
        let keeper = home.state("keeper");
        assert_eq!(home.run(&["stop", NAME, "--session", SESSION]), "stopped");
        assert!(!home.state_path().exists());
        home.wait("the keeper to end", || !home.runs(&keeper));
    };
    stop(&home);

    // The machine is up for hours when it is opened, or its work was cut
    // off more than two days ago: it comes back and isn't told to go on.
    home.boot("a-third-boot", Duration::from_secs(2 * 3600));
    fs::write(home.state_path(), &worked).unwrap();
    assert_eq!(home.run(&["claude-recover"]), recovered);
    // The launcher notes its start a moment after the keeper is up.
    home.wait("the session to start again", || home.starts().len() == 3);
    assert_eq!(home.starts().pop().unwrap(), format!("resume {SESSION} --saved-env"));
    stop(&home);
    home.boot("a-fourth-boot", Duration::ZERO);
    let day = Duration::from_secs(24 * 3600);
    fs::write(home.state_path(), &worked).unwrap();
    home.age_state(3 * day);
    assert_eq!(home.run(&["claude-recover"]), recovered);
    home.wait("the session to start again", || home.starts().len() == 4);
    assert_eq!(home.starts().pop().unwrap(), format!("resume {SESSION} --saved-env"));
    stop(&home);
    // After a week the file says nothing any more, and goes.
    fs::write(home.state_path(), &worked).unwrap();
    home.age_state(7 * day + Duration::from_secs(60));
    assert_eq!(home.run(&["claude-recover"]), "");
    assert!(!home.state_path().exists());

    // An idle one comes back when a tab showed it within a week, which
    // the count of tabs doesn't tell: a Mac that sleeps drops its tabs.
    let now = std::time::SystemTime::now()
        .duration_since(std::time::SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let seen = |ago: Duration| left.replace("seen=0", &format!("seen={}", now - ago.as_secs()));
    assert!(left.contains("tabs=0\n") && left.contains("seen=0\n"));
    let starts = home.starts().len();
    fs::write(home.state_path(), &left).unwrap();
    assert_eq!(home.run(&["claude-recover"]), "");
    fs::write(home.state_path(), seen(8 * day)).unwrap();
    assert_eq!(home.run(&["claude-recover"]), "");
    assert_eq!(home.state("boot"), boot);
    assert_eq!(home.starts().len(), starts);
    let yesterday = now - day.as_secs();
    fs::write(home.state_path(), seen(day)).unwrap();
    assert_eq!(
        home.run(&["claude-recover"]),
        format!("recovered {SESSION} {NAME} idle")
    );
    home.wait("Claude to register", || home.state("status") == "idle");
    // The new file is fresh, and still says when a tab last showed it:
    // the next boot brings it back too, until a week passed without one.
    assert_eq!(home.state("seen"), yesterday.to_string());
    assert_eq!(home.state("boot"), "a-fourth-boot");
    // A tab that connects, and leaves, is the last one that showed it.
    let mut tab = home.tab(SESSION).spawn().unwrap();
    home.wait("the tab to connect", || home.state("tabs") == "1");
    drop(tab.stdin.take());
    tab.wait().unwrap();
    home.wait("the tab to go", || home.state("tabs") == "0");
    let last: u64 = home.state("seen").parse().unwrap();
    assert!(last >= now && last <= now + 60, "seen={last}, now={now}");
    stop(&home);
}

#[test]
fn a_session_keeps_its_config_folder_through_a_boot() {
    let mut home = Home::new("config");
    let config = home.folder.join("work-config");
    home.environment = vec![("CLAUDE_CONFIG_DIR", config.display().to_string())];
    home.keep(&[], &["new", SESSION]);
    assert_eq!(home.state("config"), config.display().to_string());
    let registered = |home: &Home| config.join("sessions").join(format!("{}.json", home.state("pid")));
    assert!(registered(&home).exists());
    let keeper = home.state("keeper");
    signal(&keeper, libc::SIGKILL);
    home.keeper_ends();
    home.wait("Claude to end", || !registered(&home).exists());

    // The boot script has no such variable: the keeper it starts gets the
    // session's, follows Claude there, and so does the tab that looks.
    home.boot("the-next-boot", Duration::ZERO);
    let left = fs::read_to_string(home.state_path()).unwrap();
    fs::write(home.state_path(), left.replace("status=idle", "status=busy")).unwrap();
    assert_eq!(
        home.run(&["claude-recover"]),
        format!("recovered {SESSION} {NAME} busy")
    );
    home.wait("Claude to register", || {
        home.state("keeper") != keeper && home.state("status") == "idle"
    });
    assert_eq!(home.state("config"), config.display().to_string());
    assert!(registered(&home).exists());
    fs::write(registered(&home), registry_text(OTHER, "idle")).unwrap();
    let mut tab = home.tab(OTHER).spawn().unwrap();
    home.wait("the tab to connect", || home.state("tabs") == "1");
    drop(tab.stdin.take());
    tab.wait().unwrap();
    assert_eq!(home.run(&["stop", NAME, "--session", OTHER]), "stopped");
}

#[test]
fn a_session_starts_again_after_the_claude_that_is_being_stopped() {
    let mut home = Home::new("stopping");
    home.keep(&[], &["new", SESSION]);
    let first = home.state("pid");
    // Claude takes a second to end, as with work to wind up.
    fs::write(home.folder.join("stop-delay"), "1").unwrap();
    let stop = home
        .command(&["stop", NAME, "--session", SESSION])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    home.wait("the stop to begin", || home.state("status") == "stopping");
    assert!(home.runs(&first));
    // A click on the session meanwhile starts it again, once that Claude
    // is gone: two would run under one session id.
    home.name = "none".to_string();
    let mut tab = home.tab_as("open", SESSION).spawn().unwrap();
    home.wait("the session to start again", || home.starts().len() == 2);
    assert!(!home.runs(&first));
    assert!(!home.folder.join("overlaps").exists());
    assert_eq!(String::from_utf8(stop.wait_with_output().unwrap().stdout).unwrap().trim(), "stopped");
    fs::remove_file(home.folder.join("stop-delay")).unwrap();
    // The click's keeper, under a new name.
    let states = home.folder.join(".cache/zed-term/claude");
    let names = || -> Vec<String> {
        fs::read_dir(&states)
            .unwrap()
            .map(|file| file.unwrap().file_name().into_string().unwrap())
            .filter(|name| !name.contains('.'))
            .collect()
    };
    home.wait("one keeper", || names().len() == 1);
    home.name = names().remove(0);
    assert_ne!(home.name, NAME);
    home.wait("the tab to connect", || home.state("tabs") == "1");

    // A keeper of the session that died earlier left its file. A Stop of
    // the session takes it too, or a boot would bring the session back.
    let dead = states.join("claude-00000000-0000-4000-8000-00000000dead");
    let state = fs::read_to_string(home.state_path()).unwrap();
    fs::write(&dead, state.replace(&format!("keeper={}", home.state("keeper")), "keeper=1")).unwrap();
    let other = states.join("claude-00000000-0000-4000-8000-0000000other");
    fs::write(&other, fs::read_to_string(&dead).unwrap().replace(SESSION, OTHER)).unwrap();
    let name = home.name.clone();
    assert_eq!(home.run(&["stop", &name, "--session", SESSION]), "stopped");
    assert!(!dead.exists());
    assert!(other.exists());
    drop(tab.stdin.take());
    tab.wait().unwrap();

    // So does a new start of the session.
    fs::write(&dead, &state).unwrap();
    let launcher = home.folder.join("launch.sh");
    let ahead = home.run(&[
        "claude", "ahead", SESSION, "--launcher", launcher.to_str().unwrap(),
        "--size", "80", "24", "0", "0", "--expire", "30",
    ]);
    assert!(!dead.exists());
    home.name = ahead.strip_prefix("started ").unwrap().to_string();
    let name = home.name.clone();
    assert_eq!(home.run(&["stop", &name]), "stopped");
}

#[test]
fn a_session_started_ahead_is_one_keeper_behind_the_sessions_lock() {
    let mut home = Home::new("ahead");
    let launcher = home.folder.join("launch.sh");
    let ahead = [
        "claude", "ahead", SESSION, "--launcher", launcher.to_str().unwrap(),
        "--size", "100", "30", "0", "0", "--expire", "3", "--title", "claude",
    ];
    // Two at once, as a pointer that rests on "+" twice.
    let second = home.command(&ahead).stdout(Stdio::piped()).spawn().unwrap();
    let first = home.run(&ahead);
    let second = String::from_utf8(second.wait_with_output().unwrap().stdout).unwrap();
    let mut said = [first.as_str(), second.trim()];
    said.sort();
    let name = said[1].strip_prefix("started ").unwrap().to_string();
    assert_eq!(said[0], format!("kept {name}"));
    home.name = name;
    assert_eq!(home.state("session"), SESSION);
    assert_eq!(home.state("mode"), "new");
    home.wait("Claude to register", || home.state("status") == "idle");
    assert_eq!(home.starts(), [format!("new {SESSION}")]);
    // No tab took it: it ends at its limit.
    let keeper: i32 = home.state("keeper").parse().unwrap();
    let ended = home.wait("the keeper to end", || {
        // SAFETY: signal 0 only checks whether the process exists.
        unsafe { libc::kill(keeper, 0) != 0 }
    });
    assert!(ended < Duration::from_secs(6), "ended after {ended:?}");
    assert!(!home.state_path().exists());
}

#[test]
fn the_hooks_note_how_a_turn_ends() {
    let home = Home::new("turn");
    // A `claude` that says when it was run: no hook asks a model.
    home.model("#!/bin/sh\ntouch \"$HOME/model-asked\"\n");
    let input = |more: &str| {
        format!(r#"{{"session_id":"{SESSION}","permission_mode":"plan","hook_event_name":"X"{more}}}"#)
    };
    let stop = |message: &str| {
        input(&format!(r#","last_assistant_message":"{message}","stop_hook_active":false"#))
    };
    let silent = (String::new(), Some(0));

    assert_eq!(home.hook("prompt", &input("")), silent);
    let running = home.turn();
    assert_eq!(running["tempo"], "active");
    assert_eq!(running["mode"], "plan");

    // The turn ends, with a question as with anything else: done by the
    // time the hook is back.
    for message in ["Shall I go on?", "Done."] {
        home.hook("prompt", &input(""));
        let began = Instant::now();
        assert_eq!(home.hook("stop", &stop(message)), silent);
        let hook_took = began.elapsed();
        assert!(hook_took < Duration::from_millis(500), "the hook took {hook_took:?}");
        let done = home.turn();
        assert_eq!((done["state"].as_str(), done["tempo"].as_str()), (Some("done"), Some("idle")));
        assert_eq!(done["mode"], "plan");
        assert!(done.get("needs").is_none() && done.get("detail").is_none());
    }
    std::thread::sleep(Duration::from_millis(300));
    assert!(!home.folder.join("model-asked").exists());

    // An API error ended the turn.
    assert_eq!(home.hook("fail", &input(r#","error":"Overloaded""#)), silent);
    assert_eq!(home.turn()["state"], "failed");
    assert_eq!(home.turn()["detail"], "Overloaded");

    // Whatever it is given, a hook says nothing and ends with 0.
    assert_eq!(home.hook("stop", "not json"), silent);
    assert_eq!(home.hook("other", &input("")), silent);
    assert_eq!(home.turn()["state"], "failed");
    let turns = home.folder.join(".cache/zed-claude/turns");
    let log = fs::read_to_string(turns.join("turn.log")).unwrap();
    assert!(log.contains("turn stop:") && log.contains("turn other:"), "{log}");
    // The session's file and the log are all there is.
    let mut left: Vec<String> = fs::read_dir(&turns)
        .unwrap()
        .map(|file| file.unwrap().file_name().into_string().unwrap())
        .collect();
    left.sort();
    assert_eq!(left, [SESSION, "turn.log"]);
}
