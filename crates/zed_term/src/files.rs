//! Where a kept terminal's files are, under `~/.cache/zed-term`: `kept/<id>`
//! its record (see `Record`), `kept/<id>.lock` a lock its keeper holds while
//! it runs, `sock/<id>` the keeper's socket, `agent/<id>` the link to the ssh
//! agent its shell uses, `log/<id>.log` what the keeper logs, `status/<id>`
//! what its programs say about their work (see `status.rs`), `claude/<id>`
//! what the keeper of a plain Claude says of it and `claude/<id>.env` the
//! environment its launcher keeps for it (see `claude.rs`). `running/` holds
//! the records of terminals without a keeper, which the sidebar's older
//! script writes.

use anyhow::{Context as _, Result};
use std::fs;
use std::io::Write as _;
use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};

pub struct Files {
    pub record: PathBuf,
    pub lock: PathBuf,
    pub socket: PathBuf,
    pub agent: PathBuf,
    pub log: PathBuf,
    pub status: PathBuf,
    pub state: PathBuf,
    pub environment: PathBuf,
}

impl Files {
    /// The files of terminal `id`, making the folders they go in.
    pub fn of(id: &str) -> Result<Files> {
        anyhow::ensure!(valid_id(id), "not a terminal's id: {id:?}");
        let state = state_folder()?;
        private_folder(&state)?;
        for folder in ["kept", "sock", "agent", "log", "status", "claude"] {
            private_folder(&state.join(folder))?;
        }
        let mut socket = state.join("sock").join(id);
        // A socket's path has room for about 100 bytes.
        if socket.as_os_str().len() > 100 {
            socket = state.join("sock").join(&id[..16]);
        }
        Ok(Files {
            record: state.join("kept").join(id),
            lock: state.join("kept").join(format!("{id}.lock")),
            socket,
            agent: state.join("agent").join(id),
            log: state.join("log").join(format!("{id}.log")),
            status: state.join("status").join(id),
            environment: state.join("claude").join(format!("{id}.env")),
            state: state.join("claude").join(id),
        })
    }
}

/// Ids come from the sidebar: a UUID's letters, digits and dashes.
pub fn valid_id(id: &str) -> bool {
    (8..=64).contains(&id.len())
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
}

/// The folder of the plain Claudes' state files, see `claude.rs`.
pub fn claude_folder() -> Result<PathBuf> {
    let state = state_folder()?;
    private_folder(&state)?;
    let folder = state.join("claude");
    private_folder(&folder)?;
    Ok(folder)
}

/// Where a test says which boot of the host this is, see `claude::boot_id`.
pub fn boot_file() -> Option<PathBuf> {
    Some(state_folder().ok()?.join("boot-id")).filter(|path| path.is_file())
}

fn state_folder() -> Result<PathBuf> {
    let home = std::env::var_os("HOME").context("HOME isn't set")?;
    Ok(PathBuf::from(home).join(".cache").join("zed-term"))
}

/// Makes `path` a folder only this user can enter. The sidebar's older
/// script made them with the default 0775, which this tightens.
pub fn private_folder(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            anyhow::ensure!(
                metadata.file_type().is_dir(),
                "{} isn't a folder",
                path.display()
            );
            // SAFETY: getuid has no preconditions.
            let uid = unsafe { libc::getuid() };
            anyhow::ensure!(
                metadata.uid() == uid,
                "{} belongs to another user",
                path.display()
            );
            if metadata.mode() & 0o077 != 0 {
                fs::set_permissions(path, fs::Permissions::from_mode(0o700))
                    .with_context(|| format!("making {} private", path.display()))?;
            }
            Ok(())
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)
                    .with_context(|| format!("making {}", parent.display()))?;
            }
            match fs::DirBuilder::new().mode(0o700).create(path) {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    private_folder(path)
                }
                Err(error) => Err(error).with_context(|| format!("making {}", path.display())),
            }
        }
        Err(error) => Err(error).with_context(|| format!("reading {}", path.display())),
    }
}

/// A kept terminal's record, a value a line: the shell's pid, the project
/// folder, when it started (Unix seconds), `keeper`, the keeper's pid, the
/// program that keeps it, how many tabs are connected, the socket.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Record {
    pub shell: i32,
    pub folder: PathBuf,
    pub started: u64,
    pub keeper: i32,
    pub program: PathBuf,
    pub tabs: usize,
    pub socket: PathBuf,
}

impl Record {
    pub fn write(&self, path: &Path) -> Result<()> {
        let temporary = path.with_extension(format!("{}.tmp", std::process::id()));
        let text = format!(
            "{}\n{}\n{}\nkeeper\n{}\n{}\n{}\n{}\n",
            self.shell,
            self.folder.display(),
            self.started,
            self.keeper,
            self.program.display(),
            self.tabs,
            self.socket.display()
        );
        let written = fs::File::create(&temporary)
            .and_then(|mut file| file.write_all(text.as_bytes()))
            .and_then(|()| fs::rename(&temporary, path));
        if written.is_err() {
            // What a full disk left of it.
            fs::remove_file(&temporary).ok();
        }
        written.with_context(|| format!("writing {}", path.display()))
    }

    pub fn read(path: &Path) -> Result<Record> {
        let text =
            fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        let lines: Vec<&str> = text.lines().collect();
        let [shell, folder, started, "keeper", keeper, program, tabs, socket] = lines[..] else {
            anyhow::bail!("{} isn't a keeper's record", path.display());
        };
        Ok(Record {
            shell: shell.parse().context("the shell's pid")?,
            folder: folder.into(),
            started: started.parse().context("the start time")?,
            keeper: keeper.parse().context("the keeper's pid")?,
            program: program.into(),
            tabs: tabs.parse().context("the tab count")?,
            socket: socket.into(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_record_reads_back() {
        let folder = tempfile_folder();
        let record = Record {
            shell: 42,
            folder: "/home/me/project".into(),
            started: 1_700_000_000,
            keeper: 41,
            program: "/home/me/.cache/zed-term/bin/zed-term-0123456789abcdef".into(),
            tabs: 2,
            socket: "/home/me/.cache/zed-term/sock/x".into(),
        };
        let path = folder.join("record");
        record.write(&path).unwrap();
        assert_eq!(Record::read(&path).unwrap(), record);
        fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn ids_are_checked() {
        assert!(valid_id("0b4f9c1e-2d7a-4e7b-9c3a-6f1d2e3a4b5c"));
        assert!(!valid_id("../../etc"));
        assert!(!valid_id("short"));
    }

    fn tempfile_folder() -> PathBuf {
        let folder = std::env::temp_dir().join(format!("zed-term-test-{}", std::process::id()));
        fs::create_dir_all(&folder).unwrap();
        folder
    }
}
