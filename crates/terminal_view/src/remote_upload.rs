//! Files from this machine for a program in a terminal on an SSH host: an
//! image pasted from the clipboard, or files dropped on the terminal. The
//! program runs on the host, so a path here means nothing to it. The files
//! go to a folder in the host's temp directory over Zed's connection, and
//! the terminal gets their paths there.

use anyhow::{Context as _, Result};
use base64::Engine as _;
use collections::HashMap;
use futures::AsyncWriteExt as _;
use gpui::{AsyncApp, Entity};
use remote::{RemoteClient, remote_client::Interactive};
use std::{
    path::Path,
    sync::atomic::{AtomicU32, Ordering},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use util::command::Stdio;

/// Larger files would hold the terminal for too long over a slow link.
pub const MAX_BYTES: usize = 20 * 1024 * 1024;

/// The folder under the host's temp directory, followed by the account's
/// uid. Files older than a day go when the next one arrives.
const FOLDER: &str = "zed-uploads";

/// A file to store on the host, under a name made by [`upload_name`].
pub struct Upload {
    pub name: String,
    pub bytes: Vec<u8>,
}

/// Reads a file dropped or pasted on the terminal. Its size is checked
/// first, as a large one would be read into memory whole.
pub fn read_upload(path: &Path) -> Result<Upload> {
    let file_name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string());
    let metadata = std::fs::metadata(path).with_context(|| format!("can't read {file_name}"))?;
    anyhow::ensure!(
        metadata.is_file(),
        "{file_name} is a folder, only files can be sent"
    );
    anyhow::ensure!(
        metadata.len() <= MAX_BYTES as u64,
        "{file_name} is larger than {} MB",
        MAX_BYTES / 1024 / 1024
    );
    let bytes = std::fs::read(path).with_context(|| format!("can't read {file_name}"))?;
    let stem = path
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_default();
    let extension = path
        .extension()
        .map(|extension| extension.to_string_lossy().into_owned())
        .unwrap_or_default();
    Ok(Upload {
        name: upload_name(&stem, &extension),
        bytes,
    })
}

/// A file name no shell needs quoting for, and unique in the folder: files
/// sent in the same millisecond, such as "a b.txt" and "ab.txt", get
/// different counts.
pub fn upload_name(stem: &str, extension: &str) -> String {
    static COUNT: AtomicU32 = AtomicU32::new(0);
    let count = COUNT.fetch_add(1, Ordering::Relaxed);
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis())
        .unwrap_or_default();
    let stem: String = stem
        .chars()
        .filter(|char| char.is_ascii_alphanumeric() || *char == '-' || *char == '_')
        .take(40)
        .collect();
    let stem = if stem.is_empty() { "file" } else { &stem };
    let extension: String = extension
        .chars()
        .filter(|char| char.is_ascii_alphanumeric())
        .take(8)
        .collect();
    if extension.is_empty() {
        format!("{stem}-{millis}-{count}")
    } else {
        format!("{stem}-{millis}-{count}.{extension}")
    }
}

/// The program and arguments that read a file as base64 from stdin, store it
/// as `name` in the upload folder on the host and print the path it got.
pub(crate) fn store_command(windows: bool, name: &str) -> (String, Vec<String>) {
    if windows {
        let script = format!(
            "$ErrorActionPreference = 'Stop'\n\
             $dir = Join-Path $env:TEMP '{FOLDER}'\n\
             New-Item -ItemType Directory -Force $dir | Out-Null\n\
             Get-ChildItem $dir -File | Where-Object {{ $_.LastWriteTime -lt (Get-Date).AddDays(-1) }} | Remove-Item -ErrorAction SilentlyContinue\n\
             $path = Join-Path $dir '{name}'\n\
             [IO.File]::WriteAllBytes($path, [Convert]::FromBase64String([Console]::In.ReadToEnd()))\n\
             [Console]::Out.Write($path)\n"
        );
        // Encoded, the script needs no quoting on the way through ssh.
        let utf16: Vec<u8> = script
            .encode_utf16()
            .flat_map(|unit| unit.to_le_bytes())
            .collect();
        let encoded = base64::engine::general_purpose::STANDARD.encode(utf16);
        let args = ["-NoProfile", "-NonInteractive", "-EncodedCommand", &encoded];
        return ("powershell".into(), args.map(String::from).to_vec());
    }
    // /tmp is shared with the host's other accounts: they must not read the
    // files, nor make the folder first and get the files put in theirs.
    let script = format!(
        "umask 077\n\
         dir=\"${{TMPDIR:-/tmp}}/{FOLDER}-$(id -u)\"\n\
         mkdir -p \"$dir\" || exit 1\n\
         [ -O \"$dir\" ] || {{ printf '%s belongs to another account\\n' \"$dir\" >&2; exit 1; }}\n\
         chmod 700 \"$dir\" || exit 1\n\
         find \"$dir\" -type f -mmin +1440 -delete 2>/dev/null\n\
         base64 -d > \"$dir/$1\" || exit 1\n\
         printf '%s' \"$dir/$1\"\n"
    );
    let args = ["-c", &script, "sh", name];
    ("sh".into(), args.map(String::from).to_vec())
}

/// Stores `upload` on the host of `client` and returns its path there.
pub async fn store(
    client: &Entity<RemoteClient>,
    upload: Upload,
    cx: &mut AsyncApp,
) -> Result<String> {
    anyhow::ensure!(
        upload.bytes.len() <= MAX_BYTES,
        "{} is larger than {} MB",
        upload.name,
        MAX_BYTES / 1024 / 1024
    );
    let command = client.read_with(cx, |client, _| {
        let windows = client.remote_platform().os.is_windows();
        let (program, args) = store_command(windows, &upload.name);
        client.build_command(
            Some(program),
            &args,
            &HashMap::default(),
            None,
            None,
            Interactive::No,
        )
    })?;
    let encoded = base64::engine::general_purpose::STANDARD.encode(&upload.bytes);
    // A dropped connection would hold the upload until ssh gives up, and an
    // upload you cancel ends its ssh as well.
    let mut child = util::command::new_command(&command.program)
        .args(&command.args)
        .envs(&command.env)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let output = async {
        let mut stdin = child.stdin.take().context("the upload has no stdin")?;
        stdin.write_all(encoded.as_bytes()).await?;
        // The end of stdin tells the host the file is complete.
        drop(stdin);
        anyhow::Ok(child.output().await?)
    };
    // Time for what goes over the connection at 50 KB a second.
    let limit = Duration::from_secs(30) + Duration::from_millis(encoded.len() as u64 / 50);
    let timeout = cx.background_executor().timer(limit);
    let output = futures::select_biased! {
        output = futures::FutureExt::fuse(output) => output?,
        _ = futures::FutureExt::fuse(timeout) => anyhow::bail!(
            "storing {} on the host took longer than {} s",
            upload.name,
            limit.as_secs()
        ),
    };
    anyhow::ensure!(
        output.status.success(),
        "storing {} on the host failed: {}",
        upload.name,
        String::from_utf8_lossy(&output.stderr).trim()
    );
    // The script prints the path last, after anything the host's shell
    // startup files print.
    let stdout = String::from_utf8_lossy(&output.stdout);
    let path = stdout
        .trim_end()
        .rsplit('\n')
        .next()
        .unwrap_or_default()
        .trim()
        .to_string();
    anyhow::ensure!(
        !path.is_empty(),
        "the host didn't say where it stored {}",
        upload.name
    );
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_safe_for_a_shell() {
        let name = upload_name("Screen Shot 2026 (1)", "png");
        assert!(name.starts_with("ScreenShot20261-"));
        assert!(name.ends_with(".png"));
        assert!(
            name.chars()
                .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
        );
        assert!(upload_name("", "").starts_with("file-"));
        assert!(!upload_name("x", "").contains('.'));
        assert_ne!(upload_name("a b", "txt"), upload_name("ab", "txt"));
    }

    #[test]
    fn reading_checks_the_file_first() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("shot 1.png");
        std::fs::write(&file, b"png").unwrap();
        let upload = read_upload(&file).unwrap();
        assert_eq!(upload.bytes, b"png");
        assert!(upload.name.starts_with("shot1-") && upload.name.ends_with(".png"));

        let error = read_upload(dir.path()).err().unwrap().to_string();
        assert!(error.contains("is a folder"), "{error}");
        let big = dir.path().join("big.bin");
        std::fs::File::create(&big)
            .unwrap()
            .set_len(MAX_BYTES as u64 + 1)
            .unwrap();
        let error = read_upload(&big).err().unwrap().to_string();
        assert!(error.contains("larger than"), "{error}");
        assert!(read_upload(&dir.path().join("gone.png")).is_err());
    }

    #[test]
    fn store_commands_name_the_file() {
        let (program, args) = store_command(false, "shot-1.png");
        assert_eq!(program, "sh");
        assert_eq!(args[0], "-c");
        assert!(args[1].contains("base64 -d"));
        assert_eq!(&args[2..], ["sh", "shot-1.png"]);

        let (program, args) = store_command(true, "shot-1.png");
        assert_eq!(program, "powershell");
        assert_eq!(args[2], "-EncodedCommand");
        let script = base64::engine::general_purpose::STANDARD
            .decode(&args[3])
            .unwrap();
        let units: Vec<u16> = script
            .chunks(2)
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
            .collect();
        let script = String::from_utf16(&units).unwrap();
        assert!(script.contains("Join-Path $dir 'shot-1.png'"));
        assert!(script.contains("FromBase64String"));
    }

    #[cfg(unix)]
    #[test]
    fn stored_files_only_their_owner_reads() {
        use std::os::unix::fs::PermissionsExt as _;

        let tmp = tempfile::tempdir().unwrap();
        let (program, args) = store_command(false, "shot-1.png");
        let output = futures::executor::block_on(async {
            let mut child = util::command::new_command(program)
                .args(&args)
                .env("TMPDIR", tmp.path())
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            let mut stdin = child.stdin.take().unwrap();
            stdin
                .write_all(
                    base64::engine::general_purpose::STANDARD
                        .encode(b"png")
                        .as_bytes(),
                )
                .await
                .unwrap();
            drop(stdin);
            child.output().await.unwrap()
        });
        assert!(output.status.success());
        let path = std::path::PathBuf::from(String::from_utf8(output.stdout).unwrap());
        assert_eq!(std::fs::read(&path).unwrap(), b"png");
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&path), 0o600);
        let dir = path.parent().unwrap();
        assert_eq!(mode(dir), 0o700);
        assert!(
            dir.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("zed-uploads-")
        );
    }
}
