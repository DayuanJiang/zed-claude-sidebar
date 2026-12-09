//! Terminals the sidebar starts, on the driving side: the script that runs
//! one on an SSH host, the `zed-term` program that keeps it there, telling
//! their tabs apart, reading what runs on a host, stopping one and counting
//! its viewers. See `claude_sessions::terminal` for their records and the
//! `zed_term` crate for the program.

use anyhow::{Context as _, Result};
use claude_sessions::{LiveSession, terminal as records};
use collections::HashMap;
use futures::{FutureExt as _, future::Shared};
use gpui::{AppContext as _, AsyncApp, Task, WeakEntity};
use settings::Settings as _;
use sha2::{Digest as _, Sha256};
use std::path::{Path, PathBuf};
use parking_lot::Mutex;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use terminal::{TaskStatus, Terminal};
use util::ResultExt as _;
use workspace::Workspace;

/// The script that shows a terminal on an SSH host, see the comment at its
/// top.
pub(crate) const ATTACH_SH: &str = include_str!("attach_term.sh");

/// The title `attach_term.sh` gives its tab while it starts.
const START_TITLE: &str = "terminal";
/// The title `attach_term.sh` and `zed-term` give their tab while it shows
/// a note and waits for Enter, as for a terminal that ended.
const MESSAGE_TITLE: &str = "terminal (message)";
/// The title `zed-term` gives a tab while another tab shows its terminal.
const WATCHING_TITLE: &str = "terminal (watching)";

/// Whether `attach_term.sh` takes `args`: `new <id>`, `open <id>` (with
/// `take` from a click) or `again <id>`, on an SSH host followed by the
/// `zed-term` program to use (or `-`), this Zed's installation and process
/// ([`zed_identity`]), the tab's own id and the lines of scrollback a new
/// terminal keeps, see [`keeper_args`].
pub(crate) fn valid_launch_args(args: &[String]) -> bool {
    let mode_ok = |mode: &str| matches!(mode, "new" | "open" | "again");
    let uuid_ok = |id: &str| uuid::Uuid::parse_str(id).is_ok();
    let keeper_ok = |name: &str| name == "-" || valid_keeper_name(name);
    match args {
        [mode, id] => mode_ok(mode) && records::valid_id(id),
        [mode, id, take] => mode == "open" && take == "take" && records::valid_id(id),
        [mode, id, keeper, install, process, tab, scrollback, rest @ ..] => {
            mode_ok(mode)
                && records::valid_id(id)
                && keeper_ok(keeper)
                && uuid_ok(install)
                && uuid_ok(process)
                && uuid_ok(tab)
                && scrollback.parse::<u32>().is_ok()
                && match rest {
                    [] => true,
                    [take] => mode == "open" && take == "take",
                    _ => false,
                }
        }
        _ => false,
    }
}

/// `zed-term-` and the start of the program's SHA-256.
fn valid_keeper_name(name: &str) -> bool {
    name.strip_prefix("zed-term-").is_some_and(|hash| {
        hash.len() == 16 && hash.bytes().all(|byte| byte.is_ascii_hexdigit())
    })
}

/// A terminal's tab shows it while its task runs on an SSH host, and not
/// while it shows a note or watches another tab show it; here the tab is the
/// terminal, a shell of its own.
pub(crate) fn tab_shows_session(terminal: &Terminal) -> bool {
    if matches!(terminal.breadcrumb_text.trim(), MESSAGE_TITLE | WATCHING_TITLE) {
        return false;
    }
    match terminal.task() {
        Some(task) => task.status == TaskStatus::Running,
        None => true,
    }
}

/// The tab runs the terminal's shell, or tmux in front of it, past
/// `attach_term.sh`.
pub(crate) fn tab_runs_shell(terminal: &Terminal) -> bool {
    tab_shows_session(terminal) && !tab_starts_session(terminal)
}

/// The tab still runs `attach_term.sh`.
pub(crate) fn tab_starts_session(terminal: &Terminal) -> bool {
    terminal.breadcrumb_text.trim() == START_TITLE
}

/// The tab waits for Enter while another tab shows its terminal, which
/// `zed-term` keeps.
pub(crate) fn tab_watches(terminal: &Terminal) -> bool {
    terminal.breadcrumb_text.trim() == WATCHING_TITLE
        && terminal
            .task()
            .is_some_and(|task| task.status == TaskStatus::Running)
}

/// This Zed's installation, kept in its data folder, and this process: a
/// tab's connection that the host still holds after the tab connected again,
/// or after a Zed that quit, gives way to the new one (see the `zed_term`
/// crate).
pub(crate) fn zed_identity() -> (String, String) {
    static IDENTITY: OnceLock<(String, String)> = OnceLock::new();
    IDENTITY
        .get_or_init(|| {
            let path = paths::data_dir().join("zed-term-installation");
            let install = std::fs::read_to_string(&path)
                .ok()
                .map(|text| text.trim().to_string())
                .filter(|text| uuid::Uuid::parse_str(text).is_ok())
                .unwrap_or_else(|| {
                    let install = uuid::Uuid::new_v4().to_string();
                    if let Err(error) = std::fs::write(&path, &install) {
                        log::error!("claude sidebar couldn't keep its id in {path:?}: {error}");
                    }
                    install
                });
            (install, uuid::Uuid::new_v4().to_string())
        })
        .clone()
}

/// A `zed-term` program this Zed carries for a host: the platform as
/// `uname -sm` prints it, the file, and the name it has on hosts.
struct Carried {
    platform: &'static str,
    path: PathBuf,
    name: String,
}

/// The `zed-term` programs this Zed carries: in a Mac app in
/// `Contents/Resources/zed-term`, in a build beside its program in
/// `zed-term`, or in the folder `ZED_TERM_BINARIES` names, as
/// `linux-x86_64`, `linux-aarch64` and `macos-aarch64`.
fn carried() -> &'static [Carried] {
    static CARRIED: OnceLock<Vec<Carried>> = OnceLock::new();
    CARRIED.get_or_init(|| {
        let mut folders = Vec::new();
        if let Some(folder) = std::env::var_os("ZED_TERM_BINARIES") {
            folders.push(PathBuf::from(folder));
        }
        if let Some(program_folder) = std::env::current_exe()
            .ok()
            .and_then(|program| program.parent().map(Path::to_path_buf))
        {
            folders.push(program_folder.join("../Resources/zed-term"));
            folders.push(program_folder.join("zed-term"));
        }
        let mut carried = Vec::new();
        for (platform, file) in [
            ("Linux x86_64", "linux-x86_64"),
            ("Linux aarch64", "linux-aarch64"),
            ("Darwin arm64", "macos-aarch64"),
        ] {
            let Some(path) = folders
                .iter()
                .map(|folder| folder.join(file))
                .find(|path| path.is_file())
            else {
                continue;
            };
            match std::fs::read(&path) {
                Ok(bytes) => {
                    let hash = format!("{:x}", Sha256::digest(&bytes));
                    carried.push(Carried {
                        platform,
                        path,
                        name: format!("zed-term-{}", &hash[..16]),
                    });
                }
                Err(error) => log::error!("claude sidebar can't read {path:?}: {error}"),
            }
        }
        carried
    })
}

/// `platform <uname -sm>`, then `has <name>` for each program named in the
/// arguments that the host has and runs; touching it keeps it from the
/// cleanup below. A shell setup can print lines of its own before them.
const CHECK_SH: &str = r#"echo "platform $(uname -sm)"
for name in "$@"; do
  bin=$HOME/.cache/zed-term/bin/$name
  if [ -x "$bin" ] && "$bin" version >/dev/null 2>&1; then
    touch "$bin"
    echo "has $name"
  fi
done
"#;

/// `name`: takes the program from stdin into `~/.cache/zed-term/bin/<name>`
/// once its SHA-256 matches the name. Older programs no record names (by
/// file name, as a record has the path with links resolved) and nothing ran
/// for 7 days go, and so do the logs of terminals that ended a week ago and
/// what uploads that broke off left.
const UPLOAD_SH: &str = r#"name=$1
dir=$HOME/.cache/zed-term
mkdir -p "$dir/bin" && chmod 700 "$dir" "$dir/bin" || exit 1
temp=$dir/bin/.$name.$$
cat > "$temp" || { rm -f "$temp"; exit 1; }
sum=$( (sha256sum "$temp" 2>/dev/null || shasum -a 256 "$temp") | cut -d' ' -f1)
case $sum in
  "${name#zed-term-}"*) ;;
  *) rm -f "$temp"; echo "the upload has sum $sum"; exit 1 ;;
esac
chmod 700 "$temp" && mv "$temp" "$dir/bin/$name" || exit 1
for old in "$dir"/bin/zed-term-*; do
  [ "$old" = "$dir/bin/$name" ] && continue
  grep -qsF "/${old##*/}" "$dir"/kept/* && continue
  [ -n "$(find "$old" -mtime +7 2>/dev/null)" ] && rm -f "$old"
done
find "$dir/bin" -name '.zed-term-*' -mtime +1 -exec rm -f {} + 2>/dev/null
for log in "$dir"/log/*.log; do
  [ -f "$log" ] || continue
  id=${log##*/}
  [ -f "$dir/kept/${id%.log}" ] && continue
  [ -n "$(find "$log" -mtime +7 2>/dev/null)" ] && rm -f "$log"
done
echo uploaded
"#;

/// How long a host that has this Zed's `zed-term` isn't asked again. Before
/// 2026-11-13 every new tab asked first, a command over the connection each
/// time. A program that went meanwhile leaves the tab without `zed-term`,
/// as on a host that has none (the attach scripts check that it runs).
const KEEPER_CHECKED_FOR: Duration = Duration::from_secs(10 * 60);

/// The hosts that had this Zed's `zed-term` when last asked, its name there
/// and when that was.
fn checked_keepers() -> &'static Mutex<HashMap<String, (String, Instant)>> {
    static CHECKED: OnceLock<Mutex<HashMap<String, (String, Instant)>>> = OnceLock::new();
    CHECKED.get_or_init(Default::default)
}

/// The program `host` had when last asked, and whether it is time to ask
/// again, which then counts as asked now. A tab takes the name at once
/// either way and the host is asked in the background: before 2026-11-18
/// the first tab after `KEEPER_CHECKED_FOR` waited for the answer, a command
/// over the connection (12 of the MacBook's 41 click opens of sessions
/// outside worktrees by the usage record, 147 ms against 63 ms from the
/// terminal panel to the tab at the middle).
fn known_keeper(
    checked: &mut HashMap<String, (String, Instant)>,
    host: &str,
    now: Instant,
) -> Option<(String, bool)> {
    let (name, checked_at) = checked.get_mut(host)?;
    let asks_again = now.saturating_duration_since(*checked_at) >= KEEPER_CHECKED_FOR;
    if asks_again {
        *checked_at = now;
    }
    Some((name.clone(), asks_again))
}

/// Has the next tab ask `host` again, after a check in the background that
/// didn't get an answer, as while the connection is away. The name stays:
/// a failed question says nothing about the program, and the attach scripts
/// check that it runs. Before 2026-11-19 the name went, and the tabs that
/// connected again after it each waited for a question of their own.
fn ask_again_next_time(checked: &mut HashMap<String, (String, Instant)>, host: &str, now: Instant) {
    if let Some((_, checked_at)) = checked.get_mut(host) {
        *checked_at = now.checked_sub(KEEPER_CHECKED_FOR).unwrap_or(now);
    }
}

/// A question to a host for this Zed's `zed-term` that runs now.
type KeeperCheck = Shared<Task<Option<String>>>;

/// The questions that run now, by host.
fn running_checks() -> &'static Mutex<HashMap<String, KeeperCheck>> {
    static RUNNING: OnceLock<Mutex<HashMap<String, KeeperCheck>>> = OnceLock::new();
    RUNNING.get_or_init(Default::default)
}

/// The question to `host` that runs now, or the one `start` makes, which
/// takes itself out of `checks` when it ends. The tabs that open while a
/// host is asked wait for that one answer: before 2026-11-19 each asked
/// for itself, so the tabs Zed brings back when it starts each ran the
/// check on the host, and after an update of Zed, when the host doesn't
/// have this Zed's `zed-term` yet, each sent the program there.
fn join_check(
    checks: &Mutex<HashMap<String, KeeperCheck>>,
    host: &str,
    start: impl FnOnce() -> Task<Option<String>>,
) -> KeeperCheck {
    if let Some(check) = checks.lock().get(host) {
        return check.clone();
    }
    let check = start().shared();
    checks.lock().insert(host.to_string(), check.clone());
    check
}

/// Makes sure the host of `workspace` has this Zed's `zed-term`, and gives
/// its name in `~/.cache/zed-term/bin`; `None` when this Zed has none for
/// the host or it couldn't go there, and the terminal runs as before.
pub(crate) async fn keeper_on_host(
    workspace: &WeakEntity<Workspace>,
    cx: &mut AsyncApp,
) -> Option<String> {
    if carried().is_empty() {
        return None;
    }
    let host = workspace
        .read_with(cx, |workspace, cx| {
            crate::remote::remote_folder(workspace, cx).map(|folder| folder.host)
        })
        .ok()
        .flatten();
    let Some(host) = host else {
        return check_keeper(workspace, None, cx).await;
    };
    let ask_host = |cx: &mut AsyncApp| {
        join_check(running_checks(), &host, || {
            cx.spawn({
                let workspace = workspace.clone();
                let host = host.clone();
                async move |cx| {
                    let name = check_keeper(&workspace, Some(host.clone()), cx).await;
                    running_checks().lock().remove(&host);
                    name
                }
            })
        })
    };
    if let Some((name, asks_again)) =
        known_keeper(&mut checked_keepers().lock(), &host, Instant::now())
    {
        if asks_again {
            let check = ask_host(cx);
            cx.spawn({
                let host = host.clone();
                async move |_| {
                    if check.await.is_none() {
                        ask_again_next_time(&mut checked_keepers().lock(), &host, Instant::now());
                    }
                }
            })
            .detach();
        }
        return Some(name);
    }
    ask_host(cx).await
}

/// Asks the host of `workspace`, which Zed names `host`, for this Zed's
/// `zed-term`, sends it when it isn't there, and notes the answer.
async fn check_keeper(
    workspace: &WeakEntity<Workspace>,
    host: Option<String>,
    cx: &mut AsyncApp,
) -> Option<String> {
    let carried = carried();
    let found = |name: &str| {
        if let Some(host) = &host {
            checked_keepers()
                .lock()
                .insert(host.clone(), (name.to_string(), Instant::now()));
        }
        Some(name.to_string())
    };
    let mut args = vec!["-c", CHECK_SH, "sh"];
    args.extend(carried.iter().map(|carried| carried.name.as_str()));
    let output = match crate::remote::run(workspace, "sh", &args, None, cx).await {
        Ok(output) => String::from_utf8_lossy(&output).to_string(),
        Err(error) => {
            log::error!("claude sidebar couldn't look for zed-term on the host: {error:#}");
            return None;
        }
    };
    let platform = output
        .lines()
        .find_map(|line| line.strip_prefix("platform "))
        .unwrap_or_default()
        .trim()
        .to_string();
    let Some(program) = carried.iter().find(|carried| carried.platform == platform) else {
        log::info!("claude sidebar has no zed-term for {platform:?}");
        return None;
    };
    if output
        .lines()
        .any(|line| line.strip_prefix("has ") == Some(program.name.as_str()))
    {
        return found(&program.name);
    }
    let bytes = match std::fs::read(&program.path) {
        Ok(bytes) => bytes,
        Err(error) => {
            log::error!("claude sidebar can't read {:?}: {error}", program.path);
            return None;
        }
    };
    let timeout = Duration::from_secs(30 + 10 * (bytes.len() as u64 >> 20));
    let uploaded = crate::remote::run_with_input(
        workspace,
        "sh",
        &["-c", UPLOAD_SH, "sh", &program.name],
        Some(&bytes),
        timeout,
        cx,
    )
    .await;
    match uploaded {
        Ok(output) if String::from_utf8_lossy(&output).trim().ends_with("uploaded") => {
            log::info!("claude sidebar put {} on the host", program.name);
            found(&program.name)
        }
        Ok(output) => {
            log::error!(
                "claude sidebar couldn't put zed-term on the host: {}",
                String::from_utf8_lossy(&output).trim()
            );
            None
        }
        Err(error) => {
            log::error!("claude sidebar couldn't put zed-term on the host: {error:#}");
            None
        }
    }
}

/// The script arguments of a tab of terminal `args` (`new <id>`, `open <id>`,
/// `open <id> take`) on the host of `workspace`: the `zed-term` program the
/// host has (see [`keeper_on_host`]), this Zed's identity and a new id for
/// the tab.
pub(crate) async fn keeper_args(
    workspace: &WeakEntity<Workspace>,
    args: &[String],
    cx: &mut AsyncApp,
) -> Result<Vec<String>> {
    let (mode, id, take) = match args {
        [mode, id] => (mode, id, false),
        [mode, id, take] if take == "take" => (mode, id, true),
        _ => anyhow::bail!("the terminal doesn't take {args:?}"),
    };
    let keeper = keeper_on_host(workspace, cx)
        .await
        .unwrap_or_else(|| "-".into());
    let (install, process) = zed_identity();
    let mut args = vec![
        mode.clone(),
        id.clone(),
        keeper,
        install,
        process,
        uuid::Uuid::new_v4().to_string(),
        scrollback_lines(cx).to_string(),
    ];
    if take {
        args.push("take".into());
    }
    Ok(args)
}

/// The `zed-term` this Zed carries for the machine it runs on.
fn local_carried() -> Option<&'static Carried> {
    let platform = match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => "Darwin arm64",
        ("linux", "x86_64") => "Linux x86_64",
        ("linux", "aarch64") => "Linux aarch64",
        _ => return None,
    };
    carried().iter().find(|carried| carried.platform == platform)
}

/// Whether terminals on this machine run under `zed-term`, which keeps them
/// through a closed tab and a quit of Zed, as on SSH hosts.
pub(crate) fn local_keeper_available() -> bool {
    local_carried().is_some()
}

/// Copies the program `source` to `target` through a file of its own beside
/// it, so that `target` is whole whenever it is there. The file's name is
/// this call's alone: tabs that open together each come here, and with the
/// process id alone in the name two of them wrote one file, the first
/// renamed it, and the second failed and started its tab without `zed-term`
/// (2026-11-19 on the Mac mini, at the first start of a new build, when
/// the tabs of every project came back at once).
fn put_program(source: &Path, target: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    static PUTS: AtomicUsize = AtomicUsize::new(0);
    let mut temporary = target.as_os_str().to_owned();
    temporary.push(format!(
        ".{}.{}",
        std::process::id(),
        PUTS.fetch_add(1, Ordering::Relaxed)
    ));
    let temporary = PathBuf::from(temporary);
    std::fs::copy(source, &temporary).with_context(|| format!("copying {source:?}"))?;
    std::fs::set_permissions(&temporary, std::fs::Permissions::from_mode(0o700))?;
    std::fs::rename(&temporary, target)?;
    Ok(())
}

/// Puts this Zed's `zed-term` into `~/.cache/zed-term/bin` on this machine,
/// as it goes to a host, and gives its name there. Older ones no record
/// names that nothing ran for a week go.
fn install_local_keeper() -> Result<String> {
    let program = local_carried().context("this Zed carries no zed-term for this machine")?;
    let bin = records::state_dir().join("bin");
    std::fs::create_dir_all(&bin).with_context(|| format!("making {bin:?}"))?;
    let target = bin.join(&program.name);
    if !target.is_file() {
        put_program(&program.path, &target)?;
        let used: Vec<String> = std::fs::read_dir(records::state_dir().join("kept"))
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|entry| std::fs::read_to_string(entry.path()).ok())
            .filter_map(|record| record.lines().nth(5).map(str::to_string))
            .collect();
        let week = std::time::Duration::from_secs(7 * 24 * 3600);
        for entry in std::fs::read_dir(&bin).into_iter().flatten().flatten() {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().to_string();
            let old = entry
                .metadata()
                .and_then(|metadata| metadata.modified())
                .ok()
                .and_then(|modified| modified.elapsed().ok())
                .is_some_and(|age| age > week);
            if name.starts_with("zed-term-")
                && name != program.name
                && old
                && !used.iter().any(|used| used.ends_with(&format!("/{name}")))
            {
                std::fs::remove_file(&path).log_err();
            }
        }
    }
    Ok(program.name.clone())
}

/// [`keeper_on_host`] for this machine: the name of this Zed's `zed-term`
/// in `~/.cache/zed-term/bin` here, put there when it isn't; `None` when
/// this Zed carries none for this machine.
pub(crate) async fn local_keeper(cx: &mut AsyncApp) -> Option<String> {
    if !local_keeper_available() {
        return None;
    }
    cx.background_spawn(async { install_local_keeper() })
        .await
        .log_err()
}

/// [`keeper_env`] for a Claude or pi tab on this machine: `zed-term` keeps
/// the session here too, so that a tab Zed hasn't drawn yet connects at once
/// and a drawn one gives it its size. None when this Zed carries no
/// `zed-term` for this machine, and the scripts show the session as before.
pub(crate) async fn local_keeper_env(cx: &mut AsyncApp) -> Vec<String> {
    let Some(keeper) = local_keeper(cx).await else {
        return Vec::new();
    };
    let (install, process) = zed_identity();
    vec![
        format!("ZED_TERM_KEEPER={keeper}"),
        format!("ZED_TERM_INSTALL={install}"),
        format!("ZED_TERM_PROCESS={process}"),
        format!("ZED_TERM_TAB={}", uuid::Uuid::new_v4()),
        format!("ZED_TERM_SCROLLBACK={}", scrollback_lines(cx)),
    ]
}

/// [`keeper_args`] for a tab on this machine.
pub(crate) async fn local_keeper_args(args: &[String], cx: &mut AsyncApp) -> Result<Vec<String>> {
    let (mode, id, take) = match args {
        [mode, id] => (mode, id, false),
        [mode, id, take] if take == "take" => (mode, id, true),
        _ => anyhow::bail!("the terminal doesn't take {args:?}"),
    };
    let keeper = cx
        .background_spawn(async { install_local_keeper() })
        .await
        .log_err()
        .unwrap_or_else(|| "-".into());
    let (install, process) = zed_identity();
    let mut args = vec![
        mode.clone(),
        id.clone(),
        keeper,
        install,
        process,
        uuid::Uuid::new_v4().to_string(),
        scrollback_lines(cx).to_string(),
    ];
    if take {
        args.push("take".into());
    }
    Ok(args)
}

/// Ends terminal `id`, which `zed-term` keeps on this machine, through the
/// program its record names, and tells whether it did; with
/// `only_if_idle`, not while a command runs in it or a tab of another Zed
/// shows it.
pub(crate) async fn stop_local(id: &str, only_if_idle: bool) -> Result<bool> {
    anyhow::ensure!(records::valid_id(id), "not a terminal's id: {id:?}");
    let record = records::state_dir().join("kept").join(id);
    let Ok(text) = std::fs::read_to_string(&record) else {
        return Ok(false);
    };
    let program = text
        .lines()
        .nth(5)
        .filter(|program| !program.is_empty())
        .context("the terminal's record names no program")?
        .to_string();
    let mut command = util::command::new_command(&program);
    command.arg("stop").arg(id);
    if only_if_idle {
        command.arg("--only-for").arg(zed_identity().0);
    }
    let output = command
        .stdin(util::command::Stdio::null())
        .output()
        .await
        .with_context(|| format!("running {program}"))?;
    let said = String::from_utf8_lossy(&output.stdout);
    match said.lines().map(str::trim).rfind(|line| !line.is_empty()) {
        Some("stopped") => Ok(true),
        Some("gone" | "busy" | "shown") => Ok(false),
        other => anyhow::bail!("ending the terminal printed {other:?}"),
    }
}

/// The variables that tell Claude's and pi's start scripts on the host of
/// `workspace` to have `zed-term` keep the session (see `attach.sh` and
/// `attach_pi.sh`), as `NAME=value` for `env`; none when the host has no
/// `zed-term`, and the scripts keep it as before. `previous` is what the
/// tab's command was before it connected again, whose tab id it keeps.
pub(crate) async fn keeper_env(
    workspace: &WeakEntity<Workspace>,
    previous: &[String],
    cx: &mut AsyncApp,
) -> Vec<String> {
    let Some(keeper) = keeper_on_host(workspace, cx).await else {
        return Vec::new();
    };
    let tab = previous
        .iter()
        .find_map(|arg| arg.strip_prefix("ZED_TERM_TAB="))
        .filter(|tab| uuid::Uuid::parse_str(tab).is_ok())
        .map(str::to_string)
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let (install, process) = zed_identity();
    vec![
        format!("ZED_TERM_KEEPER={keeper}"),
        format!("ZED_TERM_INSTALL={install}"),
        format!("ZED_TERM_PROCESS={process}"),
        format!("ZED_TERM_TAB={tab}"),
        format!("ZED_TERM_SCROLLBACK={}", scrollback_lines(cx)),
    ]
}

/// The script arguments of the tab whose script ran with `previous` (see
/// [`keeper_args`]) to show terminal `id` again after its connection
/// dropped: the same tab id, so that the host gives the tab's old connection
/// up for it.
pub(crate) async fn again_args(
    workspace: &WeakEntity<Workspace>,
    id: &str,
    previous: &[String],
    cx: &mut AsyncApp,
) -> Result<Vec<String>> {
    let tab = previous
        .get(5)
        .filter(|tab| valid_launch_args(previous) && uuid::Uuid::parse_str(tab).is_ok())
        .cloned()
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let keeper = keeper_on_host(workspace, cx)
        .await
        .unwrap_or_else(|| "-".into());
    let (install, process) = zed_identity();
    Ok(vec![
        "again".into(),
        id.into(),
        keeper,
        install,
        process,
        tab,
        scrollback_lines(cx).to_string(),
    ])
}

/// The scrollback a kept terminal keeps: Zed's own setting for terminals
/// (`terminal.max_scroll_history_lines`), 10000 lines by default; `zed-term`
/// keeps at most 100000.
pub(crate) fn scrollback_lines(cx: &mut AsyncApp) -> usize {
    cx.update(|cx| {
        terminal::terminal_settings::TerminalSettings::get_global(cx)
            .max_scroll_history_lines
            .unwrap_or(10_000)
    })
}

/// Records terminal `args` (`new <id>`), whose shell `pid` runs in a tab on
/// this machine, in the project folder `folder`. A terminal here runs in
/// its tab alone, so only a new one can be shown.
pub(crate) fn record_local(args: &[String], pid: u32, folder: &Path) -> Result<()> {
    match args {
        [mode, id] if mode == "new" && records::valid_id(id) => {
            records::record_local(id, pid, folder)
                .with_context(|| format!("recording terminal {id}"))
        }
        [_, _] => anyhow::bail!("This terminal runs in a tab of another window."),
        _ => anyhow::bail!("the terminal doesn't take {args:?}"),
    }
}

/// The terminals running on the host of `workspace`, which Zed names `host`.
pub(crate) async fn read_running(
    workspace: &WeakEntity<Workspace>,
    host: &str,
    cx: &mut AsyncApp,
) -> Result<HashMap<String, LiveSession>> {
    let output = crate::remote::run(workspace, "sh", &["-c", records::READ_SH], None, cx).await?;
    records::parse(&String::from_utf8_lossy(&output), Some(host))
}

/// How many terminals on the host of `workspace` show terminal `id`, kept
/// by `zed-term` or in its tmux server, besides `ours`.
pub(crate) async fn other_remote_viewers(
    workspace: &WeakEntity<Workspace>,
    id: &str,
    ours: usize,
    cx: &mut AsyncApp,
) -> Result<usize> {
    anyhow::ensure!(records::valid_id(id), "not a terminal's id: {id:?}");
    let script = "kept=\"$HOME/.cache/zed-term/kept/$1\"; \
        socket=\"$HOME/.cache/zed-term/tmux/$1\"; \
        if [ -f \"$kept\" ]; then sed -n 7p \"$kept\"; \
        elif [ -S \"$socket\" ] && tmux -S \"$socket\" has-session 2>/dev/null; then \
        tmux -S \"$socket\" list-clients 2>/dev/null | wc -l; else echo 0; fi";
    let output = crate::remote::run(workspace, "sh", &["-c", script, "sh", id], None, cx).await?;
    let clients: usize = String::from_utf8_lossy(&output)
        .lines()
        .map(str::trim)
        .rfind(|line| !line.is_empty())
        .unwrap_or_default()
        .parse()
        .context("the host didn't count the tabs of the terminal")?;
    Ok(clients.saturating_sub(ours))
}

/// Ends terminal `id`, whose shell is `pid`, on the host of `workspace`,
/// with what runs in it, and tells whether it ended it. With
/// `only_if_idle`, one that runs a command, or that more terminals than
/// that show, keeps running; the host checks both right before it ends it.
pub(crate) async fn stop_remote(
    workspace: &WeakEntity<Workspace>,
    pid: u32,
    id: &str,
    only_if_idle: Option<usize>,
    cx: &mut AsyncApp,
) -> Result<bool> {
    anyhow::ensure!(records::valid_id(id), "not a terminal's id: {id:?}");
    let pid = pid.to_string();
    let ours = only_if_idle
        .map(|ours| ours.to_string())
        .unwrap_or_default();
    let (install, _) = zed_identity();
    let output = crate::remote::run(
        workspace,
        "sh",
        &["-c", STOP_SH, "sh", id, &pid, &ours, &install],
        None,
        cx,
    )
    .await?;
    let said = String::from_utf8_lossy(&output);
    match said.lines().map(str::trim).rfind(|line| !line.is_empty()) {
        Some("stopped") => Ok(true),
        Some("gone" | "busy" | "shown") => Ok(false),
        other => anyhow::bail!("ending the terminal on the host printed {other:?}"),
    }
}

/// `id pid ours install`: ends terminal `id` unless its record is gone or
/// names another shell, or, with `ours`, a command runs in it or more than
/// `ours` terminals show it. Its `zed-term` ends one it keeps, which with
/// `ours` checks that no tab of a Zed other than installation `install`
/// shows it.
const STOP_SH: &str = r#"id=$1 pid=$2 ours=$3 install=$4
state=$HOME/.cache/zed-term
kept=$state/kept/$id
if [ -f "$kept" ]; then
  [ "$(sed -n 1p "$kept")" = "$pid" ] || { echo gone; exit 0; }
  program=$(sed -n 6p "$kept")
  if [ -n "$ours" ]; then
    exec "$program" stop "$id" --only-for "$install"
  fi
  exec "$program" stop "$id"
fi
file=$state/running/$id
[ -f "$file" ] || { echo gone; exit 0; }
[ "$(sed -n 1p "$file")" = "$pid" ] || { echo gone; exit 0; }
if ! kill -0 "$pid" 2>/dev/null; then rm -f "$file"; echo gone; exit 0; fi
keep=$(sed -n 4p "$file")
socket=$state/tmux/$id
if [ -n "$ours" ]; then
  front=$(ps -o tpgid= -p "$pid" 2>/dev/null | tr -d ' ')
  case $front in '' | 0 | *[!0-9]* | "$pid") ;; *) echo busy; exit 0 ;; esac
  if [ "$keep" = tmux ]; then
    clients=$(tmux -S "$socket" list-clients 2>/dev/null | wc -l)
    [ "$clients" -gt "$ours" ] && { echo shown; exit 0; }
  fi
fi
[ "$keep" = tmux ] && tmux -S "$socket" kill-server 2>/dev/null
kill -HUP "$pid" 2>/dev/null
tries=0
while kill -0 "$pid" 2>/dev/null && [ "$tries" -lt 20 ]; do sleep 0.1; tries=$((tries + 1)); done
kill -0 "$pid" 2>/dev/null && kill -9 "$pid" 2>/dev/null
rm -f "$file"
echo stopped
"#;

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    const ID: &str = "0b4f9c1e-2d7a-4e7b-9c3a-6f1d2e3a4b5c";

    #[test]
    fn the_script_takes_only_checked_arguments() {
        let args = |args: &[&str]| args.iter().map(|arg| arg.to_string()).collect::<Vec<_>>();
        assert!(valid_launch_args(&args(&["new", ID])));
        assert!(valid_launch_args(&args(&["again", ID])));
        assert!(valid_launch_args(&args(&["open", ID, "take"])));
        assert!(!valid_launch_args(&args(&["new", "x; rm"])));
        assert!(!valid_launch_args(&args(&["fork", ID])));
        assert!(!valid_launch_args(&args(&["open", ID, "-"])));
        let keeper = "zed-term-0123456789abcdef";
        assert!(valid_launch_args(&args(&["new", ID, keeper, ID, ID, ID, "10000"])));
        assert!(valid_launch_args(&args(&["open", ID, "-", ID, ID, ID, "500", "take"])));
        assert!(!valid_launch_args(&args(&["new", ID, keeper, ID, ID, ID, "10000", "take"])));
        assert!(!valid_launch_args(&args(&["new", ID, "zed-term-x; rm", ID, ID, ID, "1"])));
        assert!(!valid_launch_args(&args(&["new", ID, keeper, "$(id)", ID, ID, "1"])));
        assert!(!valid_launch_args(&args(&["new", ID, keeper, ID, ID, ID, "1;x"])));
    }

    /// Stop ends a terminal whose record names its shell, and only that.
    #[test]
    #[allow(
        clippy::disallowed_methods,
        reason = "the script reads a real process, which the test starts and waits for"
    )]
    fn stop_ends_a_terminal_unless_it_runs_a_command() {
        let home = tempfile::tempdir().unwrap();
        let running = home.path().join(".cache/zed-term/running");
        std::fs::create_dir_all(&running).unwrap();
        let mut shell = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        std::fs::write(running.join(ID), format!("{}\n/w\n1000\n-\n", shell.id())).unwrap();
        let run = |args: &[&str]| {
            let output = std::process::Command::new("sh")
                .arg("-c")
                .arg(STOP_SH)
                .arg("sh")
                .args(args)
                .env("HOME", home.path())
                .output()
                .unwrap();
            String::from_utf8_lossy(&output.stdout).trim().to_string()
        };
        let pid = shell.id().to_string();
        assert_eq!(run(&[ID, "1", ""]), "gone", "another shell's pid");
        // Without a terminal `ps` gives no foreground group, so it counts as
        // idle and goes.
        assert_eq!(run(&[ID, &pid, "1"]), "stopped");
        shell.wait().ok();
        assert!(!running.join(ID).exists());
        assert_eq!(run(&[ID, &pid, ""]), "gone");
    }

    /// A tab never waits for a host that had `zed-term` to be asked again:
    /// it takes the name, and one check goes out for the 10 minutes after.
    #[test]
    fn a_tab_takes_the_zed_term_a_host_had() {
        let mut checked = HashMap::default();
        let start = Instant::now();
        let name = "zed-term-312ac0af16380c05".to_string();
        assert_eq!(known_keeper(&mut checked, "devbox", start), None);
        checked.insert("devbox".to_string(), (name.clone(), start));
        assert_eq!(
            known_keeper(&mut checked, "devbox", start + Duration::from_secs(60)),
            Some((name.clone(), false))
        );
        let later = start + KEEPER_CHECKED_FOR;
        assert_eq!(
            known_keeper(&mut checked, "devbox", later),
            Some((name.clone(), true))
        );
        assert_eq!(
            known_keeper(&mut checked, "devbox", later + Duration::from_secs(1)),
            Some((name, false))
        );
        assert_eq!(known_keeper(&mut checked, "pc", later), None);

        // A check in the background that got no answer keeps the name, and
        // the next tab asks again.
        ask_again_next_time(&mut checked, "devbox", later + Duration::from_secs(2));
        assert_eq!(
            known_keeper(&mut checked, "devbox", later + Duration::from_secs(3)),
            Some(("zed-term-312ac0af16380c05".to_string(), true))
        );
    }

    /// The tabs that open while a host is asked for `zed-term`, as those
    /// Zed brings back when it starts, wait for the one answer. Before
    /// 2026-11-19 each of them asked the host, and sent the program when
    /// the host didn't have it yet.
    #[gpui::test]
    async fn tabs_that_open_together_ask_a_host_once(cx: &mut gpui::TestAppContext) {
        let executor = cx.executor();
        let checks: std::sync::Arc<Mutex<HashMap<String, KeeperCheck>>> = Default::default();
        let asked = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let ask = |host: &'static str| {
            join_check(&checks, host, || {
                asked.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let executor = executor.clone();
                let checks = checks.clone();
                executor.clone().spawn(async move {
                    executor.timer(Duration::from_secs(1)).await;
                    checks.lock().remove(host);
                    Some(format!("zed-term on {host}"))
                })
            })
        };
        let tabs = [ask("devbox"), ask("devbox"), ask("devbox"), ask("mini")];
        executor.advance_clock(Duration::from_secs(1));
        for (tab, host) in tabs.into_iter().zip(["devbox", "devbox", "devbox", "mini"]) {
            assert_eq!(tab.await, Some(format!("zed-term on {host}")));
        }
        assert_eq!(asked.load(std::sync::atomic::Ordering::SeqCst), 2);
        // A tab that opens later asks again.
        let later = ask("devbox");
        executor.advance_clock(Duration::from_secs(1));
        assert_eq!(later.await, Some("zed-term on devbox".to_string()));
        assert_eq!(asked.load(std::sync::atomic::Ordering::SeqCst), 3);
    }

    /// Stop hands a terminal `zed-term` keeps to the program its record
    /// names, with this Zed's installation when it stops only an idle one.
    #[test]
    #[allow(
        clippy::disallowed_methods,
        reason = "the script runs a stand-in program, which the test waits for"
    )]
    fn stop_hands_a_kept_terminal_to_its_keeper() {
        let home = tempfile::tempdir().unwrap();
        let kept = home.path().join(".cache/zed-term/kept");
        std::fs::create_dir_all(&kept).unwrap();
        let program = home.path().join("zed-term");
        std::fs::write(&program, "#!/bin/sh\necho \"$*\"\n").unwrap();
        std::process::Command::new("chmod")
            .arg("+x")
            .arg(&program)
            .status()
            .unwrap();
        std::fs::write(
            kept.join(ID),
            format!("4242\n/w\n1000\nkeeper\n4241\n{}\n1\n/s\n", program.display()),
        )
        .unwrap();
        let run = |args: &[&str]| {
            let output = std::process::Command::new("sh")
                .arg("-c")
                .arg(STOP_SH)
                .arg("sh")
                .args(args)
                .env("HOME", home.path())
                .output()
                .unwrap();
            String::from_utf8_lossy(&output.stdout).trim().to_string()
        };
        assert_eq!(run(&[ID, "1", "", "me"]), "gone", "another shell's pid");
        assert_eq!(run(&[ID, "4242", "", "me"]), format!("stop {ID}"));
        assert_eq!(run(&[ID, "4242", "0", "me"]), format!("stop {ID} --only-for me"));
    }

    #[test]
    fn tabs_that_open_together_all_put_the_program() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source");
        std::fs::write(&source, vec![7u8; 1 << 20]).unwrap();
        let target = dir.path().join("zed-term-0123");
        let results: Vec<Result<()>> = std::thread::scope(|scope| {
            let puts: Vec<_> = (0..16)
                .map(|_| scope.spawn(|| put_program(&source, &target)))
                .collect();
            puts.into_iter().map(|put| put.join().unwrap()).collect()
        });
        for result in results {
            result.unwrap();
        }
        assert_eq!(std::fs::read(&target).unwrap().len(), 1 << 20);
        let mode = std::fs::metadata(&target).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
        // Nothing but the two files is left.
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
    }
}
