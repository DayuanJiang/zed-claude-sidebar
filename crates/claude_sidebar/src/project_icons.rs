//! Icons for the projects you use often, shown in front of their names in
//! the list. Claude makes each one once, in the project's folder, from what
//! the project holds and the titles of its sessions: the project's own icon
//! when it has one, else a small drawing. They stay on the project's machine
//! in `~/.claude/project-icons`, so every Mac shows the same icons and the
//! first one to need an icon asks Claude for it.

use std::{
    path::{Component, Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant, SystemTime},
};

use anyhow::{Context as _, Result};
use base64::Engine as _;
use chrono::{DateTime, Local};
use claude_sessions::ClaudeSession;
use collections::{HashMap, HashSet};
use futures::{AsyncWriteExt as _, FutureExt as _};
use gpui::{App, AppContext as _, AsyncApp, Context, Entity, Global, Image, ImageFormat, Task};
use gpui::{BackgroundExecutor, WeakEntity};
use util::{ResultExt as _, command::Stdio};
use workspace::Workspace;

use crate::remote;

/// A project counts as used often after this many days with a session in
/// the last [`USED_WITHIN`]. A burst of sessions on one afternoon, as for a
/// test folder, is one day.
const USED_ON_DAYS: usize = 3;
const USED_WITHIN: Duration = Duration::from_secs(14 * 24 * 60 * 60);
/// The session titles Claude gets, the latest first.
const MAX_TITLES: usize = 12;
const MAX_ICON_BYTES: usize = 1024 * 1024;
/// Drawing one took 20 to 105 s on 2026-11-02.
const DRAW_TIMEOUT: Duration = Duration::from_secs(240);
/// After a failed read of a machine's icons, the next try waits this long.
const READ_AGAIN_AFTER: Duration = Duration::from_secs(5 * 60);
/// A request that got no answer is tried again after this long, up to
/// [`MAX_TRIES`] times while Zed runs; the next start tries again.
const TRY_AGAIN_AFTER: Duration = Duration::from_secs(5 * 60);
const MAX_TRIES: usize = 3;
/// A project whose answer was no use waits this long for the next request,
/// on every Mac; the `<stem>.failed` file on its machine tells.
const ASK_AGAIN_AFTER: Duration = Duration::from_secs(7 * 24 * 60 * 60);
/// The folder under the home folder of the project's machine.
const ICON_FOLDER: &str = ".claude/project-icons";

/// Without `--strict-mcp-config` and the hooks turned off, the request also
/// runs the SessionStart hooks and starts every MCP server. Claude only
/// reads the project, and the run leaves no session behind.
const CLAUDE_ARGS: &[&str] = &[
    "-p",
    "--no-session-persistence",
    "--model",
    "sonnet",
    "--strict-mcp-config",
    "--settings",
    r#"{"disableAllHooks":true}"#,
    "--disallowedTools",
    "Bash,Write,Edit,NotebookEdit,WebFetch,WebSearch,Agent",
];

/// Where a project's icon comes from: this machine, or an SSH host through
/// a window's project there.
#[derive(Clone)]
pub(crate) enum Machine {
    Local,
    Ssh(WeakEntity<Workspace>),
}

/// A project the list wants an icon for.
pub(crate) struct WantedIcon {
    pub host: Option<String>,
    pub folder: PathBuf,
    pub titles: Vec<String>,
}

enum ReadState {
    Reading,
    Done,
    Failed(Instant),
}

/// How a request for an icon ended, when it ran.
enum Drawing {
    Icon(Arc<Image>),
    /// Claude answered, but with nothing that can be shown: noted on the
    /// machine, so it isn't asked again for [`ASK_AGAIN_AFTER`].
    BadAnswer(anyhow::Error),
}

#[derive(Default)]
pub(crate) struct ProjectIcons {
    /// By machine (`None` for this one) and [`icon_stem`].
    images: HashMap<(Option<String>, String), Arc<Image>>,
    /// Projects whose last answer was no use, as their machine noted.
    failed: HashSet<(Option<String>, String)>,
    read: HashMap<Option<String>, ReadState>,
    /// Projects Claude was asked about since Zed started: one try each,
    /// unless it didn't answer.
    asked: HashSet<(Option<String>, PathBuf)>,
    /// Projects whose request didn't get an answer, as when the window's
    /// project it ran through went away: when to try again, and how often
    /// it was tried.
    retry: HashMap<(Option<String>, PathBuf), (Instant, usize)>,
    drawing: Option<Task<()>>,
    reads: HashMap<Option<String>, Task<()>>,
}

struct GlobalProjectIcons(Entity<ProjectIcons>);

impl Global for GlobalProjectIcons {}

impl ProjectIcons {
    pub(crate) fn global(cx: &mut App) -> Entity<Self> {
        if let Some(icons) = cx.try_global::<GlobalProjectIcons>() {
            return icons.0.clone();
        }
        let icons = cx.new(|_| Self::default());
        cx.set_global(GlobalProjectIcons(icons.clone()));
        icons
    }

    pub(crate) fn image(&self, host: &Option<String>, folder: &Path) -> Option<Arc<Image>> {
        self.images.get(&(host.clone(), icon_stem(folder))).cloned()
    }

    /// Whether the next [`Self::want`] can ask for this project's icon, so
    /// the list works out its titles only then.
    pub(crate) fn may_ask(&self, host: &Option<String>, folder: &Path) -> bool {
        let stem = (host.clone(), icon_stem(folder));
        let project = (host.clone(), folder.to_path_buf());
        self.drawing.is_none()
            && !self.images.contains_key(&stem)
            && !self.failed.contains(&stem)
            && !self.asked.contains(&project)
            && self
                .retry
                .get(&project)
                .is_none_or(|(at, _)| Instant::now() >= *at)
    }

    /// Reads the icons of the machines not read yet, and once a machine's
    /// are read, asks Claude for the first wanted icon it doesn't have.
    /// Only a finished read or drawing tells the sidebars.
    pub(crate) fn want(
        &mut self,
        wanted: Vec<WantedIcon>,
        machines: HashMap<Option<String>, Machine>,
        cx: &mut Context<Self>,
    ) {
        for (host, machine) in &machines {
            let read_now = match self.read.get(host) {
                None => true,
                Some(ReadState::Failed(at)) => at.elapsed() >= READ_AGAIN_AFTER,
                Some(ReadState::Reading | ReadState::Done) => false,
            };
            if read_now {
                self.start_read(host.clone(), machine.clone(), cx);
            }
        }
        let next = wanted.into_iter().find(|wanted| {
            matches!(self.read.get(&wanted.host), Some(ReadState::Done))
                && machines.contains_key(&wanted.host)
                && self.may_ask(&wanted.host, &wanted.folder)
        });
        let Some(wanted) = next else {
            return;
        };
        let Some(machine) = machines.get(&wanted.host).cloned() else {
            return;
        };
        self.asked
            .insert((wanted.host.clone(), wanted.folder.clone()));
        self.drawing = Some(cx.spawn(async move |this, cx| {
            let stem = icon_stem(&wanted.folder);
            let prompt = prompt(&wanted.folder, &wanted.titles);
            let folder = wanted.folder.display();
            let (image, failed, unanswered) =
                match draw(&machine, &wanted.folder, &stem, &prompt, cx).await {
                    Ok(Drawing::Icon(image)) => (Some(image), false, false),
                    Ok(Drawing::BadAnswer(error)) => {
                        log::error!("claude sidebar: no icon for {folder}: {error:#}");
                        note_failure(&machine, &stem, cx).await.log_err();
                        (None, true, false)
                    }
                    // Claude didn't answer, as when the connection dropped or
                    // the window's project it ran through went away.
                    Err(error) => {
                        log::error!("claude sidebar: no icon for {folder}: {error:#}");
                        (None, false, true)
                    }
                };
            this.update(cx, |this, cx| {
                this.drawing = None;
                let project = (wanted.host.clone(), wanted.folder.clone());
                if unanswered {
                    let tries = this.retry.get(&project).map_or(0, |(_, tries)| *tries) + 1;
                    if tries < MAX_TRIES {
                        this.asked.remove(&project);
                        this.retry
                            .insert(project, (Instant::now() + TRY_AGAIN_AFTER, tries));
                    }
                }
                if failed {
                    this.failed.insert((wanted.host.clone(), stem.clone()));
                }
                if let Some(image) = image {
                    this.images.insert((wanted.host, stem), image);
                }
                cx.notify();
            })
            .log_err();
        }));
    }

    fn start_read(&mut self, host: Option<String>, machine: Machine, cx: &mut Context<Self>) {
        self.read.insert(host.clone(), ReadState::Reading);
        let task = cx.spawn({
            let host = host.clone();
            async move |this, cx| {
                let result = read_icons(&machine, cx).await;
                this.update(cx, |this, cx| {
                    match result {
                        Ok(mut folder) => {
                            // An SVG wins over a PNG, and that over an ICO, as
                            // two Macs may have saved one each.
                            folder.icons.sort_by_key(|(name, _)| format_rank(name));
                            for (name, image) in folder.icons {
                                if let Some((stem, _)) = name.rsplit_once('.') {
                                    this.images.insert((host.clone(), stem.to_string()), image);
                                }
                            }
                            for stem in folder.failed {
                                this.failed.insert((host.clone(), stem));
                            }
                            this.read.insert(host, ReadState::Done);
                        }
                        Err(error) => {
                            log::error!("claude sidebar: reading project icons failed: {error:#}");
                            this.read.insert(host, ReadState::Failed(Instant::now()));
                        }
                    }
                    cx.notify();
                })
                .log_err();
            }
        });
        self.reads.insert(host, task);
    }
}

/// The name of a project's icon file without its extension: the folder
/// written the way Claude names its folders under `~/.claude/projects`.
pub(crate) fn icon_stem(folder: &Path) -> String {
    folder
        .to_string_lossy()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect()
}

/// Whether you use the project often: on [`USED_ON_DAYS`] different days of
/// the last [`USED_WITHIN`], counting the days its sessions started and last
/// changed on.
pub(crate) fn used_often(sessions: &[ClaudeSession], now: SystemTime) -> bool {
    let mut days = HashSet::default();
    for session in sessions {
        for time in [session.created, session.modified] {
            if now.duration_since(time).is_ok_and(|age| age <= USED_WITHIN) {
                days.insert(DateTime::<Local>::from(time).date_naive());
                if days.len() >= USED_ON_DAYS {
                    return true;
                }
            }
        }
    }
    false
}

/// The titles Claude gets for the project, the latest first. A project
/// without any isn't drawn yet: an empty folder tells nothing.
pub(crate) fn session_titles(sessions: &[ClaudeSession]) -> Vec<String> {
    let mut sessions: Vec<&ClaudeSession> = sessions
        .iter()
        .filter(|session| !session.title.trim().is_empty())
        .collect();
    sessions.sort_by_key(|session| std::cmp::Reverse(session.modified));
    let mut titles: Vec<String> = Vec::new();
    for session in sessions {
        let title = session.title.trim().to_string();
        if !titles.contains(&title) {
            titles.push(title);
        }
        if titles.len() == MAX_TITLES {
            break;
        }
    }
    titles
}

fn prompt(folder: &Path, titles: &[String]) -> String {
    let name = folder
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| folder.to_string_lossy().into_owned());
    let titles: String = titles.iter().map(|title| format!("- {title}\n")).collect();
    format!(
        "Find or make an icon for the project in the current folder. The sidebar of the \
         Zed editor shows it at 16 by 16 pixels in front of the project's name, on light \
         and on dark themes.\n\
         \n\
         The folder may be empty or nearly empty, as projects often start that way; then go \
         by its name and by the titles of the Claude sessions held in it.\n\
         Folder: {name}\n\
         Session titles:\n\
         {titles}\n\
         Look at the project briefly: its README, package or config files and top-level \
         folder names. Use only a few file reads.\n\
         \n\
         If the project has an icon or logo of its own, a favicon, app icon or logo image \
         made for this project that shows on light and on dark backgrounds, reply with one \
         line: FILE <path of the file, relative to the project folder>. Only .svg, .png and \
         .ico files count. A framework's default icon (such as the Next.js, Vite or React \
         ones) and icons in a folder that holds a copy of another project don't count.\n\
         \n\
         Otherwise draw a new SVG icon:\n\
         - viewBox=\"0 0 16 16\" width=\"16\" height=\"16\";\n\
         - a rounded square background (rx=\"3.5\") filling the whole box, in one solid \
         color that suits the project;\n\
         - on it, one simple white symbol that says what the project is about; if no symbol \
         fits, one or two white letters;\n\
         - flat shapes only: no gradients, no text smaller than 7 px, no images, no external \
         references.\n\
         Then reply with the SVG only, starting with <svg and ending with </svg>.\n\
         \n\
         Reply with nothing else.\n"
    )
}

#[derive(Debug, PartialEq)]
pub(crate) enum Answer {
    /// An SVG Claude drew.
    Drawn(String),
    /// The project's own icon, relative to its folder.
    OwnFile(PathBuf),
}

/// Reads Claude's answer: a `FILE <path>` line, or an SVG, also with text
/// around it.
pub(crate) fn parse_answer(text: &str) -> Result<Answer> {
    for line in text.lines() {
        let Some(path) = line.trim().strip_prefix("FILE ") else {
            continue;
        };
        let path = PathBuf::from(path.trim().trim_matches('`'));
        anyhow::ensure!(
            path.components()
                .all(|part| matches!(part, Component::Normal(_))),
            "Claude named a file outside the project: {}",
            path.display()
        );
        anyhow::ensure!(
            path.extension()
                .and_then(|extension| image_format(&extension.to_string_lossy()))
                .is_some(),
            "Claude named a file that is no .svg, .png or .ico: {}",
            path.display()
        );
        return Ok(Answer::OwnFile(path));
    }
    let start = text.find("<svg").context("Claude's answer has no icon")?;
    let end = text[start..]
        .rfind("</svg>")
        .context("Claude's SVG has no end")?;
    let svg = &text[start..start + end + "</svg>".len()];
    anyhow::ensure!(svg.len() <= MAX_ICON_BYTES, "Claude's SVG is too large");
    Ok(Answer::Drawn(svg.to_string()))
}

fn image_format(extension: &str) -> Option<ImageFormat> {
    match extension.to_ascii_lowercase().as_str() {
        "svg" => Some(ImageFormat::Svg),
        "png" => Some(ImageFormat::Png),
        "ico" => Some(ImageFormat::Ico),
        _ => None,
    }
}

/// The icon in a file named `<stem>.<extension>`.
fn icon_from_file(name: &str, bytes: Vec<u8>) -> Option<(String, Arc<Image>)> {
    let (stem, extension) = name.rsplit_once('.')?;
    let format = image_format(extension)?;
    (!bytes.is_empty() && bytes.len() <= MAX_ICON_BYTES)
        .then(|| (stem.to_string(), Arc::new(Image::from_bytes(format, bytes))))
}

/// The formats in the order a project's icons are taken, the last first.
const FORMAT_ORDER: [&str; 3] = ["ico", "png", "svg"];

fn format_rank(name: &str) -> usize {
    name.rsplit_once('.')
        .and_then(|(_, extension)| {
            FORMAT_ORDER
                .iter()
                .position(|format| extension.eq_ignore_ascii_case(format))
        })
        .unwrap_or_default()
}

/// What a machine's icon folder holds.
#[derive(Default)]
struct IconFolder {
    /// By file name.
    icons: Vec<(String, Arc<Image>)>,
    /// The stems of projects whose answer was no use lately.
    failed: Vec<String>,
}

/// Prints `<file name>\t<base64>` for each icon, and `FAILED\t<stem>` for
/// each project whose answer was no use within [`ASK_AGAIN_AFTER`]. A host
/// without the folder prints nothing.
const READ_ICONS_SH: &str = r#"dir="$HOME/.claude/project-icons"
[ -d "$dir" ] || exit 0
for f in "$dir"/*; do
  [ -f "$f" ] || continue
  case "$f" in
    *.failed)
      [ -n "$(find "$f" -mtime -7)" ] && printf 'FAILED\t%s\n' "$(basename "$f" .failed)"
      continue ;;
    *.svg|*.png|*.ico) ;;
    *) continue ;;
  esac
  [ "$(wc -c < "$f")" -le 1048576 ] || continue
  printf '%s\t' "${f##*/}"
  base64 < "$f" | tr -d '\n'
  echo
done
"#;

/// With the stem and the folder as arguments and the prompt on stdin: an
/// icon another Mac saved meanwhile comes back as `EXISTS\t<file
/// name>\t<base64>`, else Claude answers.
const DRAW_SH: &str = r#"dir="$HOME/.claude/project-icons"
stem="$1"; folder="$2"; shift 2
for f in "$dir/$stem".svg "$dir/$stem".png "$dir/$stem".ico; do
  [ -f "$f" ] || continue
  printf 'EXISTS\t%s\t' "${f##*/}"
  base64 < "$f" | tr -d '\n'
  echo
  exit 0
done
cd "$folder" || exit 1
exec claude "$@"
"#;

/// Prints the project's own icon (folder, path in it) as base64, if it is
/// a plain file inside the folder, also after following links.
const READ_OWN_SH: &str = r#"base=$(realpath "$1") || exit 1
src=$(realpath "$1/$2") || exit 1
case "$src" in "$base"/*) ;; *) echo "$2 is outside the project" >&2; exit 1 ;; esac
[ -f "$src" ] || { echo "$2 is no file" >&2; exit 1; }
[ "$(wc -c < "$src")" -le 1048576 ] || { echo "$2 is too large" >&2; exit 1; }
base64 < "$src" | tr -d '\n'"#;

/// Saves the base64 on stdin as the file named by the argument. Each run
/// writes its own part file, as two Macs may save at once.
const SAVE_SH: &str = r#"dir="$HOME/.claude/project-icons"
part="$dir/.$1.part$$"
mkdir -p "$dir" && base64 -d > "$part" && mv "$part" "$dir/$1""#;

/// Notes that the project's answer was no use.
const NOTE_FAILURE_SH: &str = r#"dir="$HOME/.claude/project-icons"
mkdir -p "$dir" && touch "$dir/$1.failed""#;

fn icon_folder() -> PathBuf {
    paths::home_dir().join(ICON_FOLDER)
}

async fn read_icons(machine: &Machine, cx: &mut AsyncApp) -> Result<IconFolder> {
    match machine {
        Machine::Local => {
            cx.background_spawn(async move {
                let Ok(entries) = std::fs::read_dir(icon_folder()) else {
                    return Ok(IconFolder::default());
                };
                let mut folder = IconFolder::default();
                for entry in entries.flatten() {
                    let name = entry.file_name().to_string_lossy().into_owned();
                    let Ok(meta) = entry.metadata() else {
                        continue;
                    };
                    if let Some(stem) = name.strip_suffix(".failed") {
                        if meta
                            .modified()
                            .ok()
                            .and_then(|modified| modified.elapsed().ok())
                            .is_some_and(|age| age < ASK_AGAIN_AFTER)
                        {
                            folder.failed.push(stem.to_string());
                        }
                    } else if meta.is_file()
                        && meta.len() <= MAX_ICON_BYTES as u64
                        && let Ok(bytes) = std::fs::read(entry.path())
                        && let Some((_, image)) = icon_from_file(&name, bytes)
                    {
                        folder.icons.push((name, image));
                    }
                }
                Ok(folder)
            })
            .await
        }
        Machine::Ssh(workspace) => {
            // PowerShell hosts get no icons yet.
            if remote::host_is_windows(workspace, cx)? {
                return Ok(IconFolder::default());
            }
            let output = remote::run(workspace, "sh", &["-c", READ_ICONS_SH], None, cx).await?;
            let mut folder = IconFolder::default();
            for line in String::from_utf8_lossy(&output).lines() {
                if let Some(stem) = line.strip_prefix("FAILED\t") {
                    folder.failed.push(stem.trim().to_string());
                } else if let Some((name, data)) = line.split_once('\t')
                    && let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(data.trim())
                    && let Some((_, image)) = icon_from_file(name, bytes)
                {
                    folder.icons.push((name.to_string(), image));
                }
            }
            Ok(folder)
        }
    }
}

/// Asks Claude in the project's folder, checks that what it answered can
/// be shown, and saves it.
async fn draw(
    machine: &Machine,
    folder: &Path,
    stem: &str,
    prompt: &str,
    cx: &mut AsyncApp,
) -> Result<Drawing> {
    let answer = match machine {
        Machine::Local => {
            let folder = folder.to_path_buf();
            let stem = stem.to_string();
            let prompt = prompt.to_string();
            let executor = cx.background_executor().clone();
            cx.background_spawn(
                async move { ask_locally(&folder, &stem, &prompt, &executor).await },
            )
            .await?
        }
        Machine::Ssh(workspace) => {
            anyhow::ensure!(
                !remote::host_is_windows(workspace, cx)?,
                "PowerShell hosts get no icons yet"
            );
            let folder_arg = folder.to_string_lossy().into_owned();
            let mut args = vec!["-c", DRAW_SH, "sh", stem, &folder_arg];
            args.extend_from_slice(CLAUDE_ARGS);
            log::info!("claude sidebar asks Claude for an icon for {folder_arg}");
            let output =
                remote::run_with_timeout(workspace, "sh", &args, Some(prompt), DRAW_TIMEOUT, cx)
                    .await?;
            String::from_utf8_lossy(&output).into_owned()
        }
    };
    // Another Mac saved one meanwhile.
    if let Some(found) = answer
        .lines()
        .find_map(|line| line.strip_prefix("EXISTS\t"))
    {
        let (name, data) = found.split_once('\t').context("unreadable saved icon")?;
        let bytes = base64::engine::general_purpose::STANDARD.decode(data.trim())?;
        let (_, image) = icon_from_file(name, bytes).context("the saved icon can't be read")?;
        return Ok(Drawing::Icon(image));
    }
    let (extension, bytes) = match parse_answer(&answer) {
        Ok(Answer::Drawn(svg)) => ("svg".to_string(), svg.into_bytes()),
        Ok(Answer::OwnFile(path)) => {
            let extension = path
                .extension()
                .map(|extension| extension.to_string_lossy().to_ascii_lowercase())
                .unwrap_or_default();
            match read_own_icon(machine, folder, &path, cx).await {
                Ok(bytes) => (extension, bytes),
                Err(error) => return Ok(Drawing::BadAnswer(error)),
            }
        }
        Err(error) => return Ok(Drawing::BadAnswer(error)),
    };
    let name = format!("{stem}.{extension}");
    let Some((_, image)) = icon_from_file(&name, bytes.clone()) else {
        return Ok(Drawing::BadAnswer(anyhow::anyhow!(
            "the icon is empty or too large"
        )));
    };
    // An SVG with a mistake or an icon file the decoder can't read would
    // show as a gap in front of the name.
    if let Err(error) = cx.update(|cx| image.to_image_data(cx.svg_renderer())) {
        return Ok(Drawing::BadAnswer(error.context("the icon can't be shown")));
    }
    save(machine, &name, &bytes, cx).await?;
    Ok(Drawing::Icon(image))
}

/// Runs Claude here, or gives the icon another Mac saved meanwhile in the
/// same `EXISTS` line the host's script prints.
async fn ask_locally(
    folder: &Path,
    stem: &str,
    prompt: &str,
    executor: &BackgroundExecutor,
) -> Result<String> {
    for extension in FORMAT_ORDER.iter().rev() {
        let name = format!("{stem}.{extension}");
        if let Ok(bytes) = std::fs::read(icon_folder().join(&name)) {
            let data = base64::engine::general_purpose::STANDARD.encode(bytes);
            return Ok(format!("EXISTS\t{name}\t{data}\n"));
        }
    }
    log::info!(
        "claude sidebar asks Claude for an icon for {}",
        folder.display()
    );
    let mut child = util::command::new_command("claude")
        .args(CLAUDE_ARGS)
        .current_dir(folder)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .context("starting claude")?;
    let mut stdin = child.stdin.take().context("claude has no stdin")?;
    stdin.write_all(prompt.as_bytes()).await?;
    drop(stdin);
    let output = child.output().fuse();
    let timeout = executor.timer(DRAW_TIMEOUT).fuse();
    futures::pin_mut!(output, timeout);
    let output = futures::select_biased! {
        output = output => output?,
        _ = timeout => anyhow::bail!("claude took longer than {} s", DRAW_TIMEOUT.as_secs()),
    };
    anyhow::ensure!(
        output.status.success(),
        "claude failed: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// The project's own icon Claude named, if it is a plain file inside the
/// folder, also after following links: a link in a copied project could
/// point at a key file.
async fn read_own_icon(
    machine: &Machine,
    folder: &Path,
    path: &Path,
    cx: &mut AsyncApp,
) -> Result<Vec<u8>> {
    match machine {
        Machine::Local => {
            let folder = folder.to_path_buf();
            let path = path.to_path_buf();
            cx.background_spawn(async move {
                let base = std::fs::canonicalize(&folder)?;
                let source = std::fs::canonicalize(folder.join(&path))?;
                anyhow::ensure!(
                    source.starts_with(&base),
                    "{} is outside the project",
                    path.display()
                );
                let meta = std::fs::metadata(&source)?;
                anyhow::ensure!(meta.is_file(), "{} is no file", path.display());
                anyhow::ensure!(
                    meta.len() <= MAX_ICON_BYTES as u64,
                    "{} is too large",
                    path.display()
                );
                Ok(std::fs::read(&source)?)
            })
            .await
        }
        Machine::Ssh(workspace) => {
            let folder = folder.to_string_lossy().into_owned();
            let path = path.to_string_lossy().into_owned();
            let output = remote::run(
                workspace,
                "sh",
                &["-c", READ_OWN_SH, "sh", &folder, &path],
                None,
                cx,
            )
            .await?;
            Ok(base64::engine::general_purpose::STANDARD
                .decode(String::from_utf8_lossy(&output).trim())?)
        }
    }
}

/// Saves the icon as `name` in the machine's icon folder.
async fn save(machine: &Machine, name: &str, bytes: &[u8], cx: &mut AsyncApp) -> Result<()> {
    match machine {
        Machine::Local => {
            let name = name.to_string();
            let bytes = bytes.to_vec();
            cx.background_spawn(async move {
                let dir = icon_folder();
                std::fs::create_dir_all(&dir)?;
                let part = dir.join(format!(".{name}.part{}", std::process::id()));
                std::fs::write(&part, &bytes)?;
                std::fs::rename(&part, dir.join(&name))?;
                Ok(())
            })
            .await
        }
        Machine::Ssh(workspace) => {
            let data = base64::engine::general_purpose::STANDARD.encode(bytes);
            remote::run(
                workspace,
                "sh",
                &["-c", SAVE_SH, "sh", name],
                Some(&data),
                cx,
            )
            .await?;
            Ok(())
        }
    }
}

async fn note_failure(machine: &Machine, stem: &str, cx: &mut AsyncApp) -> Result<()> {
    match machine {
        Machine::Local => {
            let stem = stem.to_string();
            cx.background_spawn(async move {
                let dir = icon_folder();
                std::fs::create_dir_all(&dir)?;
                std::fs::write(dir.join(format!("{stem}.failed")), b"")?;
                Ok(())
            })
            .await
        }
        Machine::Ssh(workspace) => {
            remote::run(
                workspace,
                "sh",
                &["-c", NOTE_FAILURE_SH, "sh", stem],
                None,
                cx,
            )
            .await?;
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session(created: SystemTime, modified: SystemTime, title: &str) -> ClaudeSession {
        ClaudeSession {
            id: format!("{title}-{created:?}"),
            cwd: PathBuf::from("/home/me/project"),
            title: title.into(),
            created,
            modified,
            git_branch: None,
            forked: false,
            forked_from: None,
            stats: Default::default(),
            path: None,
            host: None,
            agent: claude_sessions::Agent::Claude,
        }
    }

    #[test]
    fn test_a_project_is_used_often_after_three_days_in_two_weeks() {
        let now = SystemTime::now();
        let days_ago = |days: u64| now - Duration::from_secs(days * 24 * 60 * 60);
        // Ten sessions on one day are one day.
        let burst: Vec<_> = (0..10)
            .map(|ix| session(days_ago(1), days_ago(1), &format!("burst {ix}")))
            .collect();
        assert!(!used_often(&burst, now));
        // A session started on one day and used again on another counts
        // both days.
        let two = [session(days_ago(5), days_ago(2), "a")];
        assert!(!used_often(&two, now));
        let three = [
            session(days_ago(5), days_ago(2), "a"),
            session(days_ago(9), days_ago(9), "b"),
        ];
        assert!(used_often(&three, now));
        // Days before the last two weeks don't count.
        let old = [
            session(days_ago(20), days_ago(20), "a"),
            session(days_ago(30), days_ago(16), "b"),
            session(days_ago(3), days_ago(3), "c"),
        ];
        assert!(!used_often(&old, now));
    }

    #[test]
    fn test_session_titles_are_the_latest_first_without_repeats() {
        let at = |secs: u64| SystemTime::UNIX_EPOCH + Duration::from_secs(secs);
        let sessions = [
            session(at(1), at(10), "old one"),
            session(at(2), at(30), "new one"),
            session(at(3), at(20), ""),
            session(at(4), at(25), "new one"),
        ];
        assert_eq!(session_titles(&sessions), ["new one", "old one"]);
    }

    #[test]
    fn test_icon_stem_writes_the_folder_as_claude_does() {
        assert_eq!(
            icon_stem(Path::new("/home/ubuntu/company/20261008_acme")),
            "-home-ubuntu-company-20261008-acme"
        );
        assert_eq!(
            icon_stem(Path::new("/Users/me/my app.v2")),
            "-Users-me-my-app-v2"
        );
    }

    #[test]
    fn test_parse_answer() {
        let svg = r#"<svg viewBox="0 0 16 16"><rect width="16" height="16" rx="3.5"/></svg>"#;
        assert_eq!(parse_answer(svg).unwrap(), Answer::Drawn(svg.into()));
        // Text Claude adds around it is dropped.
        assert_eq!(
            parse_answer(&format!("It is a TV app.\n{svg}\nDone.")).unwrap(),
            Answer::Drawn(svg.into())
        );
        assert_eq!(
            parse_answer("FILE public/favicon.ico").unwrap(),
            Answer::OwnFile(PathBuf::from("public/favicon.ico"))
        );
        assert_eq!(
            parse_answer("FILE `app/icon.png`").unwrap(),
            Answer::OwnFile(PathBuf::from("app/icon.png"))
        );
        assert!(parse_answer("FILE ../other/logo.svg").is_err());
        assert!(parse_answer("FILE /etc/logo.svg").is_err());
        assert!(parse_answer("FILE docs/logo.jpg").is_err());
        assert!(parse_answer("I could not find anything.").is_err());
    }

    #[test]
    fn test_an_unanswered_request_waits_before_the_next_try() {
        let host = Some("devbox".to_string());
        let folder = Path::new("/home/me/project");
        let mut icons = ProjectIcons::default();
        assert!(icons.may_ask(&host, folder));
        let project = (host.clone(), folder.to_path_buf());
        icons
            .retry
            .insert(project.clone(), (Instant::now() + TRY_AGAIN_AFTER, 1));
        assert!(!icons.may_ask(&host, folder));
        icons.retry.insert(project.clone(), (Instant::now(), 1));
        assert!(icons.may_ask(&host, folder));
        icons.asked.insert(project);
        assert!(!icons.may_ask(&host, folder));
        // A project whose answer was no use waits for its note to expire.
        let other = Path::new("/home/me/other");
        icons.failed.insert((host.clone(), icon_stem(other)));
        assert!(!icons.may_ask(&host, other));
    }

    #[test]
    fn test_an_svg_wins_over_a_png_and_that_over_an_ico() {
        let mut names = vec!["-a.svg", "-a.ico", "-a.PNG", "-a.txt"];
        names.sort_by_key(|name| format_rank(name));
        assert_eq!(names, ["-a.ico", "-a.txt", "-a.PNG", "-a.svg"]);
    }

    #[test]
    fn test_icon_files_need_a_known_format() {
        assert!(icon_from_file("-home-me-a.svg", b"<svg/>".to_vec()).is_some());
        assert!(icon_from_file("-home-me-a.ICO", vec![0, 0, 1, 0]).is_some());
        assert!(icon_from_file("-home-me-a.txt", b"x".to_vec()).is_none());
        assert!(icon_from_file("-home-me-a.png", Vec::new()).is_none());
        assert!(icon_from_file("no-extension", b"x".to_vec()).is_none());
    }
}
