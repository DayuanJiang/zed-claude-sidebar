//! `zed-term search <text> <folder>...` and `zed-term index [--idle]
//! <folder>...`: the search of this machine's Claude Code transcripts for
//! the Claude sidebar, see the `claude_index` crate. A folder is the name
//! Claude Code keeps a project's transcripts under in `~/.claude/projects`,
//! or a whole path. The index is in `~/.cache/zed-claude/search`, and
//! nothing else is written.

use anyhow::{Context as _, Result};
use std::{
    io::Write as _,
    path::PathBuf,
    sync::atomic::{AtomicBool, Ordering},
    time::Instant,
};

/// Brings the index of the folders' transcripts up to date and, with a
/// `query`, prints the sessions that have it in a message, as
/// `claude_index::read_answer` reads them; without one, a line that says
/// what was read. With `idle` the program gives way to everything else on
/// the machine: the sidebar reads a host's transcripts ahead of the first
/// search with it.
pub fn run(query: Option<&str>, folders: &[&str], idle: bool) -> Result<()> {
    let home = PathBuf::from(std::env::var_os("HOME").context("HOME isn't set")?);
    anyhow::ensure!(
        query.is_none_or(|query| query.chars().count() <= claude_index::LONGEST_QUERY),
        "the text to search for has more than {} characters",
        claude_index::LONGEST_QUERY
    );
    let folders: Vec<PathBuf> = folders
        .iter()
        .map(|folder| {
            if folder.starts_with('/') {
                PathBuf::from(folder)
            } else {
                home.join(".claude/projects").join(folder)
            }
        })
        .collect();
    let threads = if idle {
        lower_priority();
        2
    } else {
        std::thread::available_parallelism().map_or(4, usize::from).min(8)
    };
    let started = Instant::now();
    let search = claude_index::Search::new(&claude_index::index_folder(&home), &folders, query);
    let nobody_reads = AtomicBool::new(false);
    std::thread::scope(|scope| {
        for _ in 0..threads {
            scope.spawn(|| {
                while search.search_next() {
                    // Zed ends the `ssh` of a search the next key replaced,
                    // which a program without a terminal learns only when
                    // it writes: an empty line after each transcript, and
                    // the search ends once nobody reads.
                    if query.is_some() && writeln!(std::io::stdout()).is_err() {
                        nobody_reads.store(true, Ordering::Relaxed);
                        search.cancel();
                    }
                }
            });
        }
    });
    anyhow::ensure!(
        !nobody_reads.load(Ordering::Relaxed),
        "nobody reads the search's answer"
    );
    let megabytes = |bytes: u64| bytes as f64 / 1e6;
    // The answer is whole all the same: the transcripts were read for it.
    let index_error = search.index_error();
    if let Some(error) = &index_error {
        eprintln!("zed-term: the search's index could not be written: {error}");
    }
    let answer = match query {
        Some(_) => claude_index::write_answer(&search.matches(), index_error.as_deref()),
        None => format!(
            "{} transcripts, {:.1} MB of them read, {} indexes started over, index {:.1} MB, {:.2} s\n",
            search.transcripts(),
            megabytes(search.transcript_bytes_read()),
            search.started_over(),
            megabytes(search.index_bytes()),
            started.elapsed().as_secs_f64(),
        ),
    };
    std::io::stdout()
        .write_all(answer.as_bytes())
        .context("writing the answer")
}

/// The lowest priority for the processor and, on Linux, for the disk
/// (the idle class, which the kernel's BFQ scheduler keeps to; with
/// another scheduler the call changes nothing). A machine has no `ionice`
/// program to rely on, so the program asks the kernel itself.
fn lower_priority() {
    #[cfg(unix)]
    // SAFETY: system calls that change this process's priorities, with
    // plain numbers.
    unsafe {
        libc::setpriority(libc::PRIO_PROCESS as _, 0, 19);
        #[cfg(target_os = "linux")]
        {
            const WHO_PROCESS: libc::c_int = 1;
            const IDLE_CLASS: libc::c_int = 3 << 13;
            libc::syscall(libc::SYS_ioprio_set, WHO_PROCESS, 0, IDLE_CLASS);
        }
    }
}
