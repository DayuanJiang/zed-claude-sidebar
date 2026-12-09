//! The slash commands and models Claude Code offers in a folder, for the
//! input box of a Claude tab. Claude Code answers the Agent SDK's
//! `initialize` control request with them before any model call, the same
//! request Claude Desktop uses. Commands that only work in the terminal
//! interface are missing from that answer and listed here.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use agent_client_protocol::schema::v1 as acp;
use anyhow::{Context as _, Result};
use base64::Engine as _;
use collections::HashMap;
use futures::{AsyncWriteExt as _, FutureExt as _, future::Shared};
use gpui::{App, AppContext as _, BackgroundExecutor, Global, Task, WeakEntity};
use serde::Deserialize;
use util::command::Stdio;
use workspace::Workspace;

use crate::remote;

/// The models `/model` can switch to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ClaudeModel {
    /// What `/model` takes.
    pub value: String,
    pub display_name: String,
    pub description: String,
    /// The model id the value stands for, as transcripts name it.
    pub resolved: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ClaudeCommands {
    pub commands: Vec<acp::AvailableCommand>,
    pub models: Vec<ClaudeModel>,
}

pub(crate) type CommandsTask = Shared<Task<Arc<ClaudeCommands>>>;

/// A list older than this is fetched again when a tab opens in its folder.
const REFRESH_AFTER: Duration = Duration::from_secs(10 * 60);

const REQUEST_ID: &str = "zed-input-box";

/// Without `--strict-mcp-config` and the hooks turned off, the request also
/// runs the SessionStart hooks and starts every MCP server, such as one
/// that asks to connect to the browser each time.
const CLAUDE_ARGS: &[&str] = &[
    "-p",
    "--input-format",
    "stream-json",
    "--output-format",
    "stream-json",
    "--verbose",
    "--no-session-persistence",
    "--strict-mcp-config",
    "--settings",
    r#"{"disableAllHooks":true}"#,
];

fn request_line() -> String {
    format!(
        r#"{{"type":"control_request","request_id":"{REQUEST_ID}","request":{{"subtype":"initialize"}}}}"#
    ) + "\n"
}

#[derive(Default)]
struct CommandsCache {
    entries: HashMap<(Option<String>, PathBuf), (Instant, CommandsTask)>,
}

impl Global for CommandsCache {}

/// The commands for `cwd` on `host`, fetched again when the last list is
/// older than [`REFRESH_AFTER`]. A failed fetch gives the commands listed
/// here only, and isn't kept.
pub(crate) fn commands_for(
    host: Option<String>,
    cwd: PathBuf,
    workspace: WeakEntity<Workspace>,
    cx: &mut App,
) -> CommandsTask {
    let key = (host.clone(), cwd.clone());
    if let Some((fetched, task)) = cx.default_global::<CommandsCache>().entries.get(&key)
        && fetched.elapsed() < REFRESH_AFTER
    {
        return task.clone();
    }
    let fetch = fetch(host, cwd, workspace, cx);
    let fetched_at = Instant::now();
    let task = cx
        .spawn({
            let key = key.clone();
            async move |cx| {
                let mut commands = match fetch.await {
                    Ok(commands) => commands,
                    Err(error) => {
                        log::error!("listing Claude's commands failed: {error:#}");
                        // The next tab asks again, as after a restart
                        // before the connection was ready.
                        cx.update(|cx| {
                            let entries = &mut cx.default_global::<CommandsCache>().entries;
                            if entries.get(&key).is_some_and(|(at, _)| *at == fetched_at) {
                                entries.remove(&key);
                            }
                        });
                        ClaudeCommands::default()
                    }
                };
                add_interactive_commands(&mut commands.commands);
                Arc::new(commands)
            }
        })
        .shared();
    cx.default_global::<CommandsCache>()
        .entries
        .insert(key, (fetched_at, task.clone()));
    task
}

fn fetch(
    host: Option<String>,
    cwd: PathBuf,
    workspace: WeakEntity<Workspace>,
    cx: &mut App,
) -> Task<Result<ClaudeCommands>> {
    if host.is_none() {
        let executor = cx.background_executor().clone();
        return cx.background_spawn(async move {
            let output = run_locally(&cwd, &executor).await?;
            parse_initialize(&output)
        });
    }
    cx.spawn(async move |cx| {
        let output = if remote::host_is_windows(&workspace, cx)? {
            let script = windows_script(&cwd);
            remote::run(
                &workspace,
                "powershell",
                &["-NoProfile", "-NonInteractive", "-Command", "-"],
                Some(&script),
                cx,
            )
            .await?
        } else {
            let project = claude_sessions::project_folder(&cwd);
            let project = project.to_string_lossy();
            let cwd = cwd.to_string_lossy();
            let mut args = vec!["-c", UNIX_SCRIPT, "sh", &cwd, &project];
            args.extend_from_slice(CLAUDE_ARGS);
            remote::run(&workspace, "sh", &args, Some(&request_line()), cx).await?
        };
        parse_initialize(&output)
    })
}

/// Runs Claude in the folder, with stdin as the script's: the session's
/// folder, or its project's when that was a worktree that is gone, which
/// the sidebar doesn't ask a host about (see `attach.sh`).
const UNIX_SCRIPT: &str =
    "cd \"$1\" 2>/dev/null || cd \"$2\" || exit 1; shift 2; exec claude \"$@\"";

/// Windows PowerShell drops the quotes of an argument it passes to a
/// program, so the settings go in a file.
fn windows_script(cwd: &Path) -> String {
    let quote = |text: &str| format!("'{}'", text.replace('\'', "''"));
    let args = CLAUDE_ARGS
        .iter()
        .take_while(|arg| **arg != "--settings")
        .map(|arg| quote(arg))
        .collect::<Vec<_>>()
        .join(" ");
    // PowerShell reads a script on stdin in the console's code page, so the
    // folders go in as base64: the session's, and its project's for when
    // that was a worktree that is gone, as in `UNIX_SCRIPT`.
    let folder = |path: &Path| {
        format!(
            "([Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('{}')))",
            base64::engine::general_purpose::STANDARD.encode(path.to_string_lossy().as_bytes())
        )
    };
    format!(
        "{utf8_output}\n\
         $settings = Join-Path $env:TEMP 'zed-claude-commands.json'\n\
         [IO.File]::WriteAllText($settings, '{{\"disableAllHooks\":true}}')\n\
         $folder = {cwd}\n\
         if (-not (Test-Path -LiteralPath $folder -PathType Container)) {{ $folder = {project} }}\n\
         Set-Location -LiteralPath $folder\n\
         {request} | claude {args} '--settings' $settings\n",
        utf8_output = remote::UTF8_OUTPUT,
        cwd = folder(cwd),
        project = folder(&claude_sessions::project_folder(cwd)),
        request = quote(request_line().trim_end()),
    )
}

async fn run_locally(cwd: &Path, executor: &BackgroundExecutor) -> Result<Vec<u8>> {
    let mut child = util::command::new_command("claude")
        .args(CLAUDE_ARGS)
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .context("starting claude")?;
    let mut stdin = child.stdin.take().context("claude has no stdin")?;
    stdin.write_all(request_line().as_bytes()).await?;
    // Claude answers and ends once stdin ends.
    drop(stdin);
    let output = child.output().fuse();
    let timeout = executor.timer(Duration::from_secs(60)).fuse();
    futures::pin_mut!(output, timeout);
    let output = futures::select_biased! {
        output = output => output?,
        _ = timeout => anyhow::bail!("claude took longer than 60 s to list its commands"),
    };
    anyhow::ensure!(
        output.status.success(),
        "claude failed: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(output.stdout)
}

#[derive(Deserialize)]
struct ResponseLine {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    response: Option<Response>,
}

#[derive(Deserialize)]
struct Response {
    #[serde(default)]
    request_id: Option<String>,
    #[serde(default)]
    response: Option<InitializeResponse>,
    #[serde(default)]
    error: Option<String>,
}

#[derive(Deserialize, Default)]
struct InitializeResponse {
    #[serde(default)]
    commands: Vec<RawCommand>,
    #[serde(default)]
    models: Vec<RawModel>,
}

#[derive(Deserialize)]
struct RawCommand {
    name: String,
    #[serde(default)]
    description: String,
    #[serde(default, rename = "argumentHint")]
    argument_hint: String,
}

#[derive(Deserialize)]
struct RawModel {
    value: String,
    #[serde(default, rename = "displayName")]
    display_name: String,
    #[serde(default)]
    description: String,
    #[serde(default, rename = "resolvedModel")]
    resolved_model: Option<String>,
}

/// Reads the `initialize` answer from Claude's output. Lines before it, such
/// as what a shell's startup files print, are skipped.
pub(crate) fn parse_initialize(output: &[u8]) -> Result<ClaudeCommands> {
    let text = String::from_utf8_lossy(output);
    let response = text
        .lines()
        .filter_map(|line| serde_json::from_str::<ResponseLine>(line.trim()).ok())
        .filter(|line| line.kind == "control_response")
        .filter_map(|line| line.response)
        .find(|response| response.request_id.as_deref() == Some(REQUEST_ID))
        .context("Claude didn't answer the request for its commands")?;
    if let Some(error) = response.error {
        anyhow::bail!("Claude refused the request for its commands: {error}");
    }
    let response = response.response.unwrap_or_default();
    let commands = response
        .commands
        .into_iter()
        // Claude's own hidden commands.
        .filter(|command| !command.name.starts_with("__"))
        .map(|command| available_command(&command.name, &command.description, &command.argument_hint))
        .collect();
    let models = response
        .models
        .into_iter()
        .map(|model| ClaudeModel {
            display_name: if model.display_name.is_empty() {
                model.value.clone()
            } else {
                model.display_name
            },
            value: model.value,
            description: model.description,
            resolved: model.resolved_model,
        })
        .collect();
    Ok(ClaudeCommands { commands, models })
}

fn available_command(name: &str, description: &str, hint: &str) -> acp::AvailableCommand {
    let command = acp::AvailableCommand::new(name, description);
    // The menu takes a command with an input for one that needs it, and its
    // Enter only completes "/compact " then; one whose argument is optional
    // ("[low|medium|high]", "<optional …>") runs at once, as in Claude.
    // "/model" says "<model>", but without one it opens Claude's picker.
    let optional = hint.starts_with('[') || hint.contains("optional") || name == "model";
    if hint.is_empty() || optional {
        command
    } else {
        command.input(acp::AvailableCommandInput::Unstructured(
            acp::UnstructuredCommandInput::new(hint),
        ))
    }
}

/// The commands of Claude Code 2.1.301's menu that the `initialize` answer
/// leaves out, as they only work in its terminal interface.
const INTERACTIVE_COMMANDS: &[(&str, &str, &str)] = &[
    ("add-dir", "Add a new working directory", "<path>"),
    ("background", "Send this session to the background and free the terminal", ""),
    ("branch", "Create a branch of the current conversation at this point", ""),
    ("btw", "Ask a quick side question without interrupting the main conversation", "<question>"),
    ("bug", "Report a bug or share your conversation", ""),
    ("cd", "Move this session to a new working directory", "<path>"),
    ("copy", "Copy Claude's last response to clipboard (or /copy N for the Nth-latest)", "[N]"),
    ("diff", "Toggle the diff panel showing uncommitted changes", ""),
    ("exit", "Exit the CLI", ""),
    ("export", "Export the current conversation to a file or clipboard", "[file]"),
    ("feedback", "Send feedback to Anthropic or report a bug", ""),
    ("fork", "Copy this conversation into a new background session and keep working here", ""),
    ("help", "Show help and available commands", ""),
    ("hooks", "View hook configurations for tool events", ""),
    ("ide", "Manage IDE integrations and show status", ""),
    ("keybindings", "Open your keyboard shortcuts file", ""),
    ("login", "Sign in with your Anthropic account", ""),
    ("memory", "Edit CLAUDE.md files and memory settings", ""),
    ("mobile", "Show QR code to download the Claude mobile app", ""),
    ("permissions", "Manage allow and deny tool permission rules", ""),
    ("plan", "Enable plan mode or view the current session plan", ""),
    ("plugin", "Manage Claude Code plugins", ""),
    ("powerup", "Discover Claude Code features through quick interactive lessons", ""),
    ("radio", "Listen to Claude FM lo-fi radio", ""),
    ("release-notes", "View release notes", ""),
    ("resume", "Resume a previous conversation", "[session]"),
    ("rewind", "Restore the code and/or conversation to a previous point", ""),
    ("sandbox", "Configure the sandbox", ""),
    ("scroll-speed", "Adjust mouse wheel scroll speed", ""),
    ("setup-bedrock", "Reconfigure Amazon Bedrock authentication, region, or model pins", ""),
    ("skills", "List available skills", ""),
    ("status", "Show Claude Code status including version, model, account, API connectivity, and tool statuses", ""),
    ("statusline", "Set up Claude Code's status line UI", ""),
    ("stickers", "Order Claude Code stickers", ""),
    ("subtask", "Send a subagent off with your full context; its result comes back here", "<task>"),
    ("tasks", "View and manage everything running in the background", ""),
    ("terminal-setup", "Install Shift+Enter key binding for newlines", ""),
    ("theme", "Change the theme", ""),
    ("tui", "Set the terminal UI renderer (default | fullscreen)", "[default|fullscreen]"),
    ("workflows", "Browse running and completed workflows", ""),
];

pub(crate) fn add_interactive_commands(commands: &mut Vec<acp::AvailableCommand>) {
    for (name, description, hint) in INTERACTIVE_COMMANDS {
        if !commands.iter().any(|command| command.name == *name) {
            commands.push(available_command(name, description, hint));
        }
    }
    commands.sort_by(|a, b| a.name.cmp(&b.name));
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The start of what Claude Code 2.1.301 printed for the request, with a
    /// hook's lines before it.
    const OUTPUT: &str = concat!(
        "Welcome from .zshenv\n",
        r#"{"type":"system","subtype":"hook_started","hook_name":"SessionStart"}"#,
        "\n",
        r#"{"type":"control_response","response":{"subtype":"success","request_id":"zed-input-box","response":{"commands":[{"name":"compact","description":"Free up context by summarizing the conversation so far","argumentHint":"<optional custom summarization instructions>"},{"name":"__remote-workflow","description":"","argumentHint":""},{"name":"code-review","description":"Review the current diff","argumentHint":"[low|medium|high]","aliases":["review"],"builtin":true}],"models":[{"value":"default","resolvedModel":"global.anthropic.claude-opus-5-5[1m]","displayName":"Default","description":"Use the default model"},{"value":"haiku","resolvedModel":"global.anthropic.claude-haiku-4-5-20251001-v1:0","displayName":"Haiku 4.5","description":"Custom Haiku model"}],"current_permission_mode":"default"}}}"#,
        "\n"
    );

    #[test]
    fn reads_commands_and_models() {
        let commands = parse_initialize(OUTPUT.as_bytes()).unwrap();
        let names: Vec<_> = commands.commands.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["compact", "code-review"]);
        // Optional arguments: Enter on the menu runs the command.
        assert!(commands.commands[0].input.is_none());
        assert!(commands.commands[1].input.is_none());
        assert!(matches!(
            &available_command("add-dir", "", "<path>").input,
            Some(acp::AvailableCommandInput::Unstructured(input)) if input.hint == "<path>"
        ));
        assert_eq!(commands.models.len(), 2);
        assert_eq!(commands.models[1].value, "haiku");
        assert_eq!(commands.models[1].display_name, "Haiku 4.5");
        assert_eq!(
            commands.models[1].resolved.as_deref(),
            Some("global.anthropic.claude-haiku-4-5-20251001-v1:0")
        );
    }

    #[test]
    fn output_without_an_answer_is_an_error() {
        assert!(parse_initialize(b"zsh: command not found: claude\n").is_err());
        let refused = r#"{"type":"control_response","response":{"subtype":"error","request_id":"zed-input-box","error":"nope"}}"#;
        let error = parse_initialize(refused.as_bytes()).unwrap_err().to_string();
        assert!(error.contains("nope"), "{error}");
    }

    #[test]
    fn interactive_commands_join_the_list_once() {
        let mut commands = parse_initialize(OUTPUT.as_bytes()).unwrap().commands;
        commands.push(available_command("resume", "already there", ""));
        add_interactive_commands(&mut commands);
        let resumes: Vec<_> = commands.iter().filter(|c| c.name == "resume").collect();
        assert_eq!(resumes.len(), 1);
        assert_eq!(resumes[0].description, "already there");
        assert!(commands.iter().any(|c| c.name == "exit"));
        let names: Vec<_> = commands.iter().map(|c| c.name.clone()).collect();
        let mut sorted = names.clone();
        sorted.sort();
        assert_eq!(names, sorted);
    }

    /// The box of a session kept with a worktree lists the worktree's
    /// commands while it is there, and the project's once it is gone, as
    /// the sidebar no longer asks the host which it is.
    #[cfg(unix)]
    #[test]
    fn lists_in_the_projects_folder_once_the_worktree_is_gone() {
        use std::os::unix::fs::PermissionsExt as _;
        let host = tempfile::tempdir().unwrap();
        let root = host.path().canonicalize().unwrap();
        let project = root.join("app");
        let kept = project.join(".claude/worktrees/kept");
        std::fs::create_dir_all(&kept).unwrap();
        // A Claude that tells where it runs and what it was given.
        let bin = root.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let claude = bin.join("claude");
        std::fs::write(&claude, "#!/bin/sh\necho \"$(pwd) $1\"\n").unwrap();
        std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o755)).unwrap();
        let runs_in = |cwd: &Path| {
            let output = futures::executor::block_on(
                util::command::new_command("sh")
                    .args(["-c", UNIX_SCRIPT, "sh"])
                    .arg(cwd)
                    .arg(claude_sessions::project_folder(cwd))
                    .args(CLAUDE_ARGS)
                    .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
                    .stdin(Stdio::null())
                    .output(),
            )
            .unwrap();
            String::from_utf8_lossy(&output.stdout).trim().to_string()
        };
        assert_eq!(runs_in(&kept), format!("{} -p", kept.display()));
        assert_eq!(
            runs_in(&project.join(".claude/worktrees/gone")),
            format!("{} -p", project.display())
        );
        assert_eq!(runs_in(&project), format!("{} -p", project.display()));
    }

    #[test]
    fn scripts_keep_the_settings_json_intact() {
        assert!(CLAUDE_ARGS.contains(&r#"{"disableAllHooks":true}"#));
        assert!(CLAUDE_ARGS.contains(&"--strict-mcp-config"));
        let folder = r"C:\Users\me\it's 日本語";
        let script = windows_script(Path::new(folder));
        assert!(script.is_ascii(), "{script}");
        assert!(script.starts_with(remote::UTF8_OUTPUT));
        let encoded = base64::engine::general_purpose::STANDARD.encode(folder.as_bytes());
        assert!(script.contains(&format!(
            "$folder = ([Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('{encoded}')))\n"
        )));
        assert!(script.contains("Set-Location -LiteralPath $folder\n"));
        assert!(script.contains(r#"WriteAllText($settings, '{"disableAllHooks":true}')"#));
        assert!(script.contains("'--strict-mcp-config' '--settings' $settings"));
        assert!(script.contains(r#"'{"type":"control_request""#));
    }
}
