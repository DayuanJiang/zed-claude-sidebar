//! Files Zed keeps on an SSH host for the commands it runs there, under
//! `~/.cache/zed-sidebar`: the environment of a command, and the start
//! scripts of the Claude sidebar's tabs. A command names its files, so its
//! command line stays a few hundred bytes.
//!
//! Until 2026-11-25 every command carried its environment on its command
//! line, and the sidebar's tabs their start scripts too: about 3 KB for a
//! terminal of the devbox, 8 KB for one of the sidebar's terminals, 25 KB
//! for a Claude tab. OpenSSH on a Mac can't start a session over a shared
//! connection (`ControlMaster`) whose request ends just under a multiple of
//! 8 KB ("mm_send_fd: sendmsg(0): Message too long"): the request fills the
//! 8 KB socket to the connection before the connection reads it, and the
//! message that hands over the terminal has no room left. A new terminal
//! of the devbox's `~/Dev/zed` on the MacBook Pro had a command of 8076
//! bytes and failed every time; commands of 8041 to 8080, 16229 to 16241
//! and 24420 to 24459 bytes failed on the Mac mini, the others not.

use crate::{
    RemoteClient, RemoteConnectionOptions,
    remote_client::{CommandTemplate, Interactive},
};
use anyhow::{Context as _, Result, anyhow};
use collections::HashMap;
use futures::{AsyncWriteExt as _, FutureExt as _, future::Shared};
use gpui::{App, AppContext as _, BackgroundExecutor, Task};
use parking_lot::Mutex;
use sha2::{Digest as _, Sha256};
use std::{
    sync::{Arc, OnceLock},
    time::{Duration, Instant},
};
use util::command::Stdio;

/// Puts stdin in `~/.cache/zed-sidebar/<name>` unless it is there, and
/// touches it. Files nobody touched for 7 days go.
pub const HOST_FILE_SH: &str = r#"umask 077
dir=$HOME/.cache/zed-sidebar
mkdir -p "$dir" || exit 1
file=$dir/$1
if [ -f "$file" ]; then
  cat > /dev/null
  touch "$file"
else
  cat > "$file.$$" && mv "$file.$$" "$file" || { rm -f "$file.$$"; exit 1; }
fi
find "$dir" -type f -mtime +7 -exec rm -f {} + 2> /dev/null
echo "host file $1"
"#;

/// How long a file put on a host is used before the host is asked for it
/// again, which touches it there.
const CHECKED_FOR: Duration = Duration::from_secs(10 * 60);

/// How long putting a file on a host may take.
const TIMEOUT: Duration = Duration::from_secs(60);

/// A command that puts a file on a host; its error as text.
type Putting = Shared<Task<Result<(), Arc<str>>>>;

/// The files put on each host, by host and name: when, and the commands
/// that put them now.
#[derive(Default)]
struct HostFiles {
    put: HashMap<(String, String), Instant>,
    putting: HashMap<(String, String), Putting>,
}

fn host_files() -> &'static Mutex<HostFiles> {
    static FILES: OnceLock<Mutex<HostFiles>> = OnceLock::new();
    FILES.get_or_init(Default::default)
}

impl RemoteClient {
    /// Keeps `content` in a file on the host, named
    /// `<label>-<the start of its SHA-256>` in `~/.cache/zed-sidebar`: the
    /// name, at once, and the task that puts it there, which a command that
    /// uses the file waits for. The host is asked once for each file, and
    /// again after 10 minutes in the background, which touches the file
    /// there; the commands that need a file while it goes there wait for
    /// that one command. Only your account reads the folder.
    pub fn host_file(&self, label: &str, content: String, cx: &App) -> (String, Task<Result<()>>) {
        let hash = format!("{:x}", Sha256::digest(content.as_bytes()));
        let name = format!("{label}-{}", &hash[..16]);
        let key = (self.connection_options().display_name(), name.clone());
        let mut files = host_files().lock();
        let put_at = files.put.get(&key).copied();
        if put_at.is_some_and(|put_at| put_at.elapsed() < CHECKED_FOR) {
            return (name, Task::ready(Ok(())));
        }
        let putting = match files.putting.get(&key) {
            Some(putting) => putting.clone(),
            None => {
                let args = [
                    "-c".to_string(),
                    HOST_FILE_SH.to_string(),
                    "sh".to_string(),
                    name.clone(),
                ];
                let command = self.build_command(
                    Some("sh".to_string()),
                    &args,
                    &HashMap::default(),
                    None,
                    None,
                    Interactive::No,
                );
                let executor = cx.background_executor().clone();
                let putting = cx
                    .background_spawn({
                        let key = key.clone();
                        async move {
                            let result = put(command, content, executor).await;
                            let mut files = host_files().lock();
                            files.putting.remove(&key);
                            match result {
                                Ok(()) => {
                                    files.put.insert(key, Instant::now());
                                    Ok(())
                                }
                                Err(error) => Err(Arc::from(format!("{error:#}"))),
                            }
                        }
                    })
                    .shared();
                files.putting.insert(key, putting.clone());
                putting
            }
        };
        drop(files);
        if put_at.is_some() {
            // The host had it a while ago: it is used now, and touched there
            // meanwhile.
            cx.background_spawn(async move {
                if let Err(error) = putting.await {
                    log::error!("couldn't keep a file on the host: {error}");
                }
            })
            .detach();
            return (name, Task::ready(Ok(())));
        }
        let task = cx.background_spawn(async move {
            putting
                .await
                .map_err(|error| anyhow!("couldn't put a file on the host: {error}"))
        });
        (name, task)
    }

    /// [`Self::build_command`] for a command whose environment goes in a
    /// file on an SSH host rather than on its command line (see the module
    /// documentation): `sh -c 'exec sh <the file> "$@"' sh <program>
    /// <args>`, where the file runs its arguments with `exec env
    /// '<name>=<value>' …`, as Zed's command line did. Other connections, a
    /// Windows host and a command without an environment take it on the
    /// command line as before.
    pub fn build_command_through_files(
        &self,
        program: Option<String>,
        args: &[String],
        env: &HashMap<String, String>,
        working_dir: Option<String>,
        port_forward: Option<(u16, String, u16)>,
        interactive: Interactive,
        cx: &App,
    ) -> Task<Result<CommandTemplate>> {
        let through_file = !env.is_empty()
            && matches!(self.connection_options(), RemoteConnectionOptions::Ssh(_))
            && !self.remote_platform().os.is_windows();
        if !through_file {
            return Task::ready(self.build_command(
                program,
                args,
                env,
                working_dir,
                port_forward,
                interactive,
            ));
        }
        let script = match environment_script(env) {
            Ok(script) => script,
            Err(error) => return Task::ready(Err(error)),
        };
        let (file, put) = self.host_file("env", script, cx);
        // Without a program the command is the login shell, as in
        // `build_command`.
        let (program, args) = match program {
            Some(program) => (program, args.to_vec()),
            None => (
                self.shell().unwrap_or_else(|| "sh".to_string()),
                vec!["-l".to_string()],
            ),
        };
        let mut command = vec![
            "-c".to_string(),
            host_file_command(None, &file),
            "sh".to_string(),
            program,
        ];
        command.extend(args);
        let command = self.build_command(
            Some("sh".to_string()),
            &command,
            &HashMap::default(),
            working_dir,
            port_forward,
            interactive,
        );
        cx.background_spawn(async move {
            put.await?;
            command
        })
    }
}

/// Runs `command`, which takes `content` on stdin.
async fn put(
    command: Result<CommandTemplate>,
    content: String,
    executor: BackgroundExecutor,
) -> Result<()> {
    let command = command?;
    let mut child = util::command::new_command(&command.program)
        .args(&command.args)
        .envs(&command.env)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let output = async {
        if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(content.as_bytes()).await?;
        }
        anyhow::Ok(child.output().await?)
    }
    .fuse();
    let timeout = executor.timer(TIMEOUT).fuse();
    futures::pin_mut!(output, timeout);
    let output = futures::select_biased! {
        output = output => output?,
        _ = timeout => anyhow::bail!("the host took longer than {} s", TIMEOUT.as_secs()),
    };
    anyhow::ensure!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(())
}

/// The script of a file on a host that runs its arguments with
/// `environment`: `sh <file> <program> <arguments>`.
pub fn environment_script(environment: &HashMap<String, String>) -> Result<String> {
    let mut assignments: Vec<String> = environment
        .iter()
        .map(|(name, value)| format!("{name}={value}"))
        .collect();
    assignments.sort();
    let mut script = String::from("exec env");
    for assignment in assignments {
        let quoted = util::shell::ShellKind::Posix
            .try_quote(&assignment)
            .context("quoting the environment")?;
        script.push(' ');
        script.push_str(&quoted);
    }
    script.push_str(" \"$@\"\n");
    Ok(script)
}

/// The `sh -c` script that runs the file `script` from [`RemoteClient::
/// host_file`] with the arguments after it, with the environment in the
/// file `environment` when there is one.
pub fn host_file_command(environment: Option<&str>, script: &str) -> String {
    match environment {
        Some(environment) => format!(
            "d=$HOME/.cache/zed-sidebar; exec sh \"$d/{environment}\" sh \"$d/{script}\" \"$@\""
        ),
        None => format!("exec sh \"$HOME/.cache/zed-sidebar/{script}\" \"$@\""),
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    /// A command on a host gets its script and environment from files
    /// there, as a command line gave them before: values with quotes, `$`,
    /// backquotes and line ends arrive as they are. A file that is there
    /// already stays, and only you can read them.
    #[test]
    fn test_a_command_runs_its_script_and_environment_from_host_files() {
        use std::os::unix::fs::PermissionsExt as _;
        use std::path::Path;
        let home = tempfile::tempdir().unwrap();
        let put = |name: &str, content: &str| {
            let output = futures::executor::block_on(async {
                let mut child = util::command::new_command("sh")
                    .args(["-c", HOST_FILE_SH, "sh", name])
                    .env("HOME", home.path())
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .spawn()
                    .unwrap();
                let mut stdin = child.stdin.take().unwrap();
                stdin.write_all(content.as_bytes()).await.unwrap();
                drop(stdin);
                child.output().await.unwrap()
            });
            assert!(output.status.success());
            assert_eq!(
                String::from_utf8_lossy(&output.stdout),
                format!("host file {name}\n")
            );
        };
        let run = |script: &str, args: &[&str], plain: Option<&str>| {
            let mut command = util::command::new_command("sh");
            command
                .args(["-c", script, "sh"])
                .args(args)
                .env("HOME", home.path());
            if let Some(plain) = plain {
                command.env("PLAIN", plain);
            }
            let output = futures::executor::block_on(command.output()).unwrap();
            String::from_utf8_lossy(&output.stdout).into_owned()
        };
        let environment = HashMap::from_iter([
            ("PLAIN".to_string(), "1".to_string()),
            (
                "AWKWARD".to_string(),
                "it's \"x\" $HOME `id` \\ end".to_string(),
            ),
            ("LINES".to_string(), "a\nb".to_string()),
        ]);
        put("env-1", &environment_script(&environment).unwrap());
        put(
            "script-1",
            "printf '%s|' \"$PLAIN\" \"$AWKWARD\" \"$LINES\" \"$@\"",
        );
        put("script-1", "echo replaced");
        assert_eq!(
            run(
                &host_file_command(Some("env-1"), "script-1"),
                &["one", "two words"],
                None
            ),
            "1|it's \"x\" $HOME `id` \\ end|a\nb|one|two words|"
        );
        assert_eq!(
            run(&host_file_command(None, "script-1"), &["three"], Some("2")),
            "2|||three|"
        );
        // A command with only its environment in a file.
        assert_eq!(
            run(
                &host_file_command(None, "env-1"),
                &["printenv", "AWKWARD"],
                None
            ),
            "it's \"x\" $HOME `id` \\ end\n"
        );
        let folder = home.path().join(".cache/zed-sidebar");
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&folder), 0o700);
        assert_eq!(mode(&folder.join("env-1")), 0o600);
    }
}
