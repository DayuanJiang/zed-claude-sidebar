//! An index of what you and Claude wrote in Claude Code's transcripts, on
//! the machine that holds them, and the search of it: for the Claude
//! sidebar's search window and search box. Zed uses it for the transcripts
//! of the machine it runs on, and `zed-term` on an SSH host; it depends on
//! nothing of Zed's, so that `zed-term` stays a small program.
//!
//! Reading the transcripts for each search was too slow. A script that
//! greps them took 16 to 39 s on the user's Mac mini (1883 MB, macOS's
//! grep) and about a minute for any text on his devbox (the four projects
//! his sidebar lists there: 1154 transcripts with their worktrees' folders,
//! 8.8 GB, which that machine doesn't keep in its file cache: reading them
//! takes what the disk takes, 170 MB a second; 2026-11-22). What a search
//! needs is a small part of those bytes: the text of your messages and of
//! Claude's text blocks was 7.0 MB of 1642 MB in two of those folders,
//! 0.43 %.
//!
//! Each transcript has an index file with those texts in order, and how
//! many bytes of the transcript it covers. A transcript only grows at its
//! end, so a search first reads what is new in the transcripts of the
//! folders asked, from the byte each index covers on, and then searches
//! the index files.

use aho_corasick::AhoCorasick;
use serde::Deserialize;
use std::{
    collections::HashMap,
    fs::{File, OpenOptions},
    io::{BufRead, BufReader, Read as _, Seek as _, SeekFrom, Write as _},
    path::{Path, PathBuf},
    sync::{
        LazyLock, Mutex, PoisonError,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
};

/// What a search found in one session's transcript.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct MessageMatch {
    /// The line of the first message of yours that has the text. Empty
    /// when a script found the message on an SSH host without `zed-term`
    /// and its record came back cut.
    pub yours: Option<String>,
    /// The line of the first text of Claude's that has it.
    pub claudes: Option<String>,
}

/// The text of a message's `content`, or of a queued message's `prompt`: a
/// string, or the text blocks of a list of blocks.
pub fn message_text(content: &serde_json::Value) -> Option<String> {
    let text = match content {
        serde_json::Value::String(text) => text.clone(),
        serde_json::Value::Array(blocks) => blocks
            .iter()
            .filter(|block| block["type"] == "text")
            .filter_map(|block| block["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n"),
        _ => return None,
    };
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_string())
}

#[derive(Deserialize)]
struct UserRecord {
    #[serde(rename = "type")]
    kind: Option<String>,
    #[serde(rename = "isMeta", default)]
    is_meta: bool,
    /// "typed" or "queued" for messages you wrote; context Claude Code
    /// injects has none.
    #[serde(rename = "promptSource")]
    prompt_source: Option<String>,
    message: Option<Content>,
}

#[derive(Deserialize)]
struct Content {
    content: serde_json::Value,
}

/// The text of a transcript line that holds a message you typed.
pub fn typed_prompt(line: &[u8]) -> Option<String> {
    let record: UserRecord = serde_json::from_slice(line).ok()?;
    if record.kind.as_deref() != Some("user")
        || record.is_meta
        || !matches!(record.prompt_source.as_deref(), Some("typed" | "queued"))
    {
        return None;
    }
    message_text(&record.message?.content)
}

#[derive(Deserialize)]
struct AttachmentRecord {
    attachment: Option<QueuedCommand>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct QueuedCommand {
    #[serde(rename = "type")]
    kind: Option<String>,
    prompt: Option<serde_json::Value>,
    command_mode: Option<String>,
    origin: Option<QueuedOrigin>,
}

#[derive(Deserialize)]
struct QueuedOrigin {
    kind: Option<String>,
}

/// The text of a message you sent while Claude worked, which Claude took
/// into that turn.
pub fn queued_text(line: &[u8]) -> Option<String> {
    let queued = serde_json::from_slice::<AttachmentRecord>(line)
        .ok()?
        .attachment?;
    if queued.kind.as_deref() != Some("queued_command")
        || queued.command_mode.as_deref() != Some("prompt")
        || queued.origin?.kind.as_deref() != Some("human")
    {
        return None;
    }
    message_text(&queued.prompt?)
}

/// The text of a transcript line that holds a message of yours: one you
/// typed, or one you sent while Claude worked and Claude took into that
/// turn, which has a record of another shape (`queued_command`), 423 of
/// them against 4300 typed ones in the devbox's last 600 transcripts on
/// 2026-11-22. Until then the search passed those by.
pub fn your_message(line: &[u8]) -> Option<String> {
    typed_prompt(line).or_else(|| queued_text(line))
}

#[derive(Deserialize)]
struct ReplyRecord {
    #[serde(rename = "type")]
    kind: Option<String>,
    /// A subagent's.
    #[serde(rename = "isSidechain", default)]
    is_sidechain: bool,
    message: ReplyMessage,
}

#[derive(Deserialize)]
struct ReplyMessage {
    #[serde(default)]
    content: Vec<serde_json::Value>,
}

/// The text Claude wrote in a transcript line: the text blocks of a reply,
/// without its tool calls and its thinking, and none for a subagent's.
pub fn reply_text(line: &[u8]) -> Option<String> {
    let reply: ReplyRecord = serde_json::from_slice(line).ok()?;
    if reply.kind.as_deref() != Some("assistant") || reply.is_sidechain {
        return None;
    }
    let text = reply
        .message
        .content
        .iter()
        .filter(|block| block["type"] == "text")
        .filter_map(|block| block["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n");
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_string())
}

/// What tells a record of yours and one of Claude's with a text block.
/// Nearly all of a transcript is in other records, of attachments and
/// requests, lines of 50 to 75 KB: they are passed by with this one look,
/// and only the others are read as JSON. Should the patterns not build,
/// every line is read as JSON.
static KINDS: LazyLock<Option<AhoCorasick>> = LazyLock::new(|| {
    AhoCorasick::new([
        r#""type":"assistant""#,
        r#""type":"text","text":""#,
        r#""type":"queued_command""#,
        r#""commandMode":"prompt""#,
        r#""origin":{"kind":"human"}"#,
        r#""promptSource":"typed""#,
        r#""promptSource":"queued""#,
    ])
    .ok()
});
const ASSISTANT: usize = 0;
/// Claude Code writes each block of a reply as a record of its own, so a
/// record with a text block holds no tool call.
const TEXT_BLOCK: usize = 1;
/// The three marks of a message you sent while Claude worked. Claude Code
/// sends what a background task tells the same way, with other marks.
const QUEUED_COMMAND: usize = 2;
const PROMPT_MODE: usize = 3;
const FROM_YOU: usize = 4;

/// Whose text an index file's piece is.
const YOURS: u8 = b'Y';
const CLAUDES: u8 = b'C';

/// The piece of the index for a transcript's line, if it holds a message
/// of yours or a text of Claude's.
fn piece_of(line: &[u8]) -> Option<(u8, String)> {
    let (mut yours, mut claudes, mut text_block) = (false, false, false);
    let mut queued = [false; 3];
    match KINDS.as_ref() {
        Some(kinds) => {
            for kind in kinds.find_iter(line) {
                match kind.pattern().as_usize() {
                    ASSISTANT => claudes = true,
                    TEXT_BLOCK => text_block = true,
                    QUEUED_COMMAND => queued[0] = true,
                    PROMPT_MODE => queued[1] = true,
                    FROM_YOU => queued[2] = true,
                    _ => yours = true,
                }
            }
        }
        None => (yours, claudes, text_block) = (true, true, true),
    }
    if yours || queued == [true; 3] {
        if let Some(text) = your_message(line) {
            return Some((YOURS, text));
        }
    }
    if claudes && text_block {
        return Some((CLAUDES, reply_text(line)?));
    }
    None
}

/// Whether `id` is shaped like a session's id, which names its
/// transcript: Claude Code's are UUIDs.
pub fn is_session_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .chars()
            .all(|char| char.is_ascii_hexdigit() || char == '-')
}

/// The folder of the index for the transcripts under `home`:
/// `~/.cache/zed-claude/search`, next to the sidebar's marks.
pub fn index_folder(home: &Path) -> PathBuf {
    home.join(".cache/zed-claude/search")
}

/// What an index file starts with: its kind and version, and five numbers
/// at fixed places, so that the line can be written anew where it is.
const MAGIC: &str = "zed-claude-search-2";
const HEADER_BYTES: u64 = 128;
/// As much of a transcript's first line as tells it from another
/// transcript at the same place.
const FIRST_LINE_BYTES: u64 = 4096;
/// How many of the last bytes an index covers tell that the transcript
/// still has what was read.
const LAST_BYTES: u64 = 64;
/// A line of a transcript longer than this is passed by: a file of 300 MB
/// without a line break took as much memory for each search (review,
/// 2026-11-22).
const LONGEST_LINE: usize = 64 * 1024 * 1024;
/// How much of a file is read at once.
const READ_BYTES: usize = 1024 * 1024;
/// The index file gets what was read of a transcript each time this much
/// text is ready, so that a search that was given up, or a machine that
/// went down, leaves what it read.
const WRITE_BYTES: usize = 4 * 1024 * 1024;
/// The longest line a search gives back of a message: a pasted line can
/// be megabytes long, and a row shows some two hundred characters around
/// the match.
const MATCH_CHARS: usize = 2000;
const MATCH_LEAD_CHARS: usize = 200;
/// The longest text that is searched for: a pasted one of 100,000
/// characters kept `zed-term` busy for half a minute (review, 2026-11-22).
pub const LONGEST_QUERY: usize = 200;

#[derive(Clone, Copy, Debug, PartialEq)]
struct Header {
    /// The bytes of the transcript the index covers: whole lines.
    covered: u64,
    /// The length of the index file, with this header.
    length: u64,
    /// Marks of the transcript's first line and of the last bytes the
    /// index covers. A transcript only grows at its end; one that has
    /// other bytes at these places was written anew. With the first line
    /// alone, a transcript replaced by one with the same first line and
    /// at least the old length kept its index for good (review,
    /// 2026-11-22).
    first_line: u64,
    last_bytes: u64,
    /// A mark of the texts the index file holds, which tells damage to
    /// them: a wrong length in the file made the texts behind it
    /// unfindable for good (the same review).
    texts: u64,
}

impl Header {
    fn new() -> Self {
        Self {
            covered: 0,
            length: HEADER_BYTES,
            first_line: 0,
            last_bytes: 0,
            texts: mark_of(MARK_START, &[]),
        }
    }

    fn read(index: &mut File) -> Option<Self> {
        let mut bytes = [0; HEADER_BYTES as usize];
        index.seek(SeekFrom::Start(0)).ok()?;
        index.read_exact(&mut bytes).ok()?;
        let text = std::str::from_utf8(&bytes).ok()?;
        let mut fields = text.strip_suffix('\n')?.split_ascii_whitespace();
        if fields.next()? != MAGIC {
            return None;
        }
        let mut number = || u64::from_str_radix(fields.next()?, 16).ok();
        let header = Self {
            covered: number()?,
            length: number()?,
            first_line: number()?,
            last_bytes: number()?,
            texts: number()?,
        };
        (header.length >= HEADER_BYTES && header.length <= index.metadata().ok()?.len())
            .then_some(header)
    }

    fn write(self, index: &mut File) -> std::io::Result<()> {
        let mut text = format!(
            "{MAGIC} {:016x} {:016x} {:016x} {:016x} {:016x}",
            self.covered, self.length, self.first_line, self.last_bytes, self.texts
        );
        while (text.len() as u64) < HEADER_BYTES - 1 {
            text.push(' ');
        }
        text.push('\n');
        index.seek(SeekFrom::Start(0))?;
        index.write_all(text.as_bytes())
    }
}

/// A number that tells some bytes from others (FNV-1a), the same in every
/// build of this code. `mark` is [`MARK_START`], or the mark of the bytes
/// before these.
fn mark_of(mark: u64, bytes: &[u8]) -> u64 {
    bytes.iter().fold(mark, |mark, byte| {
        (mark ^ u64::from(*byte)).wrapping_mul(0x100000001b3)
    })
}
const MARK_START: u64 = 0xcbf29ce484222325;

/// The mark of a transcript's first line, once that line is whole.
fn first_line_mark(transcript: &mut File) -> std::io::Result<Option<u64>> {
    transcript.seek(SeekFrom::Start(0))?;
    let mut start = Vec::new();
    (&mut *transcript)
        .take(FIRST_LINE_BYTES)
        .read_to_end(&mut start)?;
    Ok(match start.iter().position(|byte| *byte == b'\n') {
        Some(end) => Some(mark_of(MARK_START, &start[..end])),
        None if start.len() as u64 == FIRST_LINE_BYTES => Some(mark_of(MARK_START, &start)),
        None => None,
    })
}

/// The mark of the transcript's last bytes before `covered`.
fn last_bytes_mark(transcript: &mut File, covered: u64) -> std::io::Result<u64> {
    let from = covered.saturating_sub(LAST_BYTES);
    transcript.seek(SeekFrom::Start(from))?;
    let mut bytes = Vec::new();
    (&mut *transcript)
        .take(covered - from)
        .read_to_end(&mut bytes)?;
    Ok(mark_of(MARK_START, &bytes))
}

/// Whether an index file's texts are whole: each with whose it is, its
/// length and as many bytes of text.
fn texts_are_whole(texts: &[u8]) -> bool {
    let mut rest = texts;
    while let Some((whose, after)) = rest.split_first() {
        let Some((length, after)) = after.split_first_chunk::<4>() else {
            return false;
        };
        let Some((text, after)) = after.split_at_checked(u32::from_le_bytes(*length) as usize)
        else {
            return false;
        };
        if !matches!(*whose, YOURS | CLAUDES) || std::str::from_utf8(text).is_err() {
            return false;
        }
        rest = after;
    }
    true
}

/// Makes `folder` with its parents, for this user alone, and takes the
/// others' rights off one that is there: the index holds the text of your
/// messages and Claude's answers, and with a usual umask its files and
/// folders could be read by the machine's other users, where Claude Code
/// keeps the transcripts to you (review, 2026-11-22).
fn private_folder(folder: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(folder)?;
        if std::fs::metadata(folder)?.permissions().mode() & 0o077 != 0 {
            std::fs::set_permissions(folder, std::fs::Permissions::from_mode(0o700))?;
        }
        Ok(())
    }
    #[cfg(not(unix))]
    std::fs::create_dir_all(folder)
}

/// Opens an index file, made for this user alone when it isn't there, and
/// takes the others' rights off one that is.
fn open_index(index: &Path) -> std::io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let file = options.open(index)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        if file.metadata()?.permissions().mode() & 0o077 != 0 {
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
    }
    Ok(file)
}

/// What [`read_line`] met.
enum Line {
    /// A whole line, in the buffer, without its line break.
    Whole,
    /// A whole line longer than [`LONGEST_LINE`], which the buffer doesn't
    /// hold.
    TooLong,
    /// The file's end, after the start of a line whose end isn't written
    /// yet, or after nothing.
    End,
}

/// Reads the next line of `reader` into `line` and says how many bytes of
/// the file it took. A line that goes on past [`LONGEST_LINE`] is read to
/// its end without being kept.
fn read_line(reader: &mut impl BufRead, line: &mut Vec<u8>) -> std::io::Result<(Line, u64)> {
    line.clear();
    let mut taken = 0;
    let mut too_long = false;
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            return Ok((Line::End, taken));
        }
        let (part, whole) = match available.iter().position(|byte| *byte == b'\n') {
            Some(end) => (&available[..end], true),
            None => (available, false),
        };
        if !too_long {
            if line.len() + part.len() > LONGEST_LINE {
                too_long = true;
                line.clear();
            } else {
                line.extend_from_slice(part);
            }
        }
        let used = part.len() + usize::from(whole);
        reader.consume(used);
        taken += used as u64;
        if whole {
            let kind = if too_long { Line::TooLong } else { Line::Whole };
            return Ok((kind, taken));
        }
    }
}

/// How much a search read, for the numbers its callers print, and what
/// went wrong with the index.
#[derive(Default)]
struct Read {
    transcript_bytes: AtomicU64,
    index_bytes: AtomicU64,
    started_over: AtomicUsize,
    /// Index files another search or the reading ahead held: they were
    /// searched as they were.
    held: AtomicUsize,
    /// The first error of reading or writing an index file.
    index_error: Mutex<Option<String>>,
}

impl Read {
    fn index_failed(&self, index: &Path, error: &std::io::Error) {
        self.index_error
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get_or_insert_with(|| format!("{}: {error}", index.display()));
    }
}

/// What [`indexed_texts`] did with a transcript.
#[derive(Debug, PartialEq)]
enum Indexed {
    /// The texts of the transcript, as an index file holds them: for
    /// each, whose it is, its length in four bytes and the text.
    Texts(Vec<u8>),
    /// The index is up to date, or another one brings it up to date, and
    /// nobody asked for the texts.
    Done,
    /// The search was given up meanwhile.
    GivenUp,
}

/// Brings the index file of `transcript` up to date and, with
/// `wants_texts`, gives the transcript's texts.
///
/// The index file is locked meanwhile, without waiting: when another
/// search, or the sidebar's reading ahead, holds it, that one reads the
/// transcript, and this one takes what the index file has, as far as its
/// first line says, which is written last. The next search finds the
/// rest. A search that waited for the lock hung for as long as a reader
/// at the lowest priority took, or one that was stopped (review,
/// 2026-11-22).
///
/// When the index file can't be opened, read or written, as in a folder
/// that can't be written or on a full disk, the transcript's texts are
/// read into memory and the answer is the same, only slower; the error is
/// noted. Before, such a transcript was left out, and a search found
/// nothing or a part without saying so (the same review).
fn indexed_texts(
    transcript: &Path,
    index_path: &Path,
    wants_texts: bool,
    cancelled: &AtomicBool,
    read: &Read,
) -> std::io::Result<Indexed> {
    let mut index = match open_index(index_path) {
        Ok(index) => Some(index),
        Err(error) => {
            read.index_failed(index_path, &error);
            None
        }
    };
    let held = match index.as_ref().map(File::try_lock) {
        Some(Err(std::fs::TryLockError::WouldBlock)) => true,
        // Where files can't be locked, the index is left alone.
        Some(Err(std::fs::TryLockError::Error(error))) => {
            read.index_failed(index_path, &error);
            index = None;
            false
        }
        Some(Ok(())) | None => false,
    };
    if index.is_none() && !wants_texts {
        return Ok(Indexed::Done);
    }
    if held && let Some(held) = index.as_mut() {
        read.held.fetch_add(1, Ordering::Relaxed);
        if !wants_texts {
            return Ok(Indexed::Done);
        }
        let mut texts = Vec::new();
        if let Some(header) = Header::read(held) {
            held.seek(SeekFrom::Start(HEADER_BYTES))?;
            (&mut *held)
                .take(header.length - HEADER_BYTES)
                .read_to_end(&mut texts)?;
            // One that is being written anew right now can have other
            // texts than its first line says.
            if mark_of(MARK_START, &texts) != header.texts || !texts_are_whole(&texts) {
                texts.clear();
            }
        }
        return Ok(Indexed::Texts(texts));
    }

    let mut transcript = File::open(transcript)?;
    let length = transcript.metadata()?.len();
    let first_line = first_line_mark(&mut transcript)?;
    // What the index file has, when it is this transcript's: one that got
    // shorter, or has other bytes where the index's first and last ones
    // were, was written anew, and its index starts over; so does one whose
    // texts are damaged.
    let mut texts = Vec::new();
    let mut header = None;
    if let Some(index) = index.as_mut()
        && let Some(found) = Header::read(index)
    {
        let transcripts = found.covered <= length
            && (found.covered == 0
                || (Some(found.first_line) == first_line
                    && last_bytes_mark(&mut transcript, found.covered)? == found.last_bytes));
        let whole = transcripts && {
            if wants_texts {
                index.seek(SeekFrom::Start(HEADER_BYTES))?;
                (&mut *index)
                    .take(found.length - HEADER_BYTES)
                    .read_to_end(&mut texts)?;
                mark_of(MARK_START, &texts) == found.texts && texts_are_whole(&texts)
            } else {
                true
            }
        };
        if whole {
            header = Some(found);
        } else {
            texts.clear();
        }
    }
    let mut header = header.unwrap_or_else(|| {
        if index
            .as_ref()
            .is_some_and(|index| index.metadata().is_ok_and(|index| index.len() > 0))
        {
            read.started_over.fetch_add(1, Ordering::Relaxed);
        }
        Header::new()
    });
    read.index_bytes
        .fetch_add(header.length, Ordering::Relaxed);

    let mut given_up = false;
    if let Some(first_line) = first_line
        && header.covered < length
    {
        header.first_line = first_line;
        transcript.seek(SeekFrom::Start(header.covered))?;
        let mut reader = BufReader::with_capacity(READ_BYTES, &mut transcript);
        let mut line = Vec::new();
        // The texts read since the index file last got some.
        let mut new = Vec::new();
        let mut covered = header.covered;
        loop {
            if cancelled.load(Ordering::Relaxed) {
                given_up = true;
                break;
            }
            let (kind, taken) = read_line(&mut reader, &mut line)?;
            read.transcript_bytes.fetch_add(taken, Ordering::Relaxed);
            match kind {
                // A last line that is still being written is read once it
                // is whole.
                Line::End => break,
                Line::TooLong => {}
                Line::Whole => {
                    if let Some((whose, text)) = piece_of(&line) {
                        new.push(whose);
                        new.extend_from_slice(
                            &u32::try_from(text.len()).unwrap_or(u32::MAX).to_le_bytes(),
                        );
                        new.extend_from_slice(text.as_bytes());
                    }
                }
            }
            covered += taken;
            if new.len() >= WRITE_BYTES {
                drop(reader);
                let last_bytes = last_bytes_mark(&mut transcript, covered)?;
                write_texts(&mut index, index_path, &mut header, covered, last_bytes, &new, read);
                if wants_texts {
                    texts.append(&mut new);
                }
                new.clear();
                transcript.seek(SeekFrom::Start(covered))?;
                reader = BufReader::with_capacity(READ_BYTES, &mut transcript);
            }
        }
        drop(reader);
        // A line that isn't whole yet leaves the index as it is.
        if covered > header.covered {
            let last_bytes = last_bytes_mark(&mut transcript, covered)?;
            write_texts(&mut index, index_path, &mut header, covered, last_bytes, &new, read);
            if wants_texts {
                texts.append(&mut new);
            }
        }
    }
    Ok(if given_up {
        Indexed::GivenUp
    } else if wants_texts {
        Indexed::Texts(texts)
    } else {
        Indexed::Done
    })
}

/// Writes the texts read since the last time behind the ones the index
/// file holds, and then its first line, which says that they count. When
/// that fails, the index file is left to itself for this search, which
/// goes on with what it has in memory.
fn write_texts(
    index: &mut Option<File>,
    index_path: &Path,
    header: &mut Header,
    covered: u64,
    last_bytes: u64,
    new: &[u8],
    read: &Read,
) {
    let next = Header {
        covered,
        length: header.length + new.len() as u64,
        first_line: header.first_line,
        last_bytes,
        texts: mark_of(header.texts, new),
    };
    if let Some(file) = index.as_mut() {
        let written = (|| {
            file.set_len(header.length)?;
            file.seek(SeekFrom::Start(header.length))?;
            file.write_all(new)?;
            next.write(file)
        })();
        if let Err(error) = written {
            read.index_failed(index_path, &error);
            *index = None;
        }
    }
    *header = next;
}

/// The text to search for, in lower case, with a quick look that tells
/// most index files apart without making their texts lower case.
struct Query {
    lowered: String,
    /// The text's bytes in any case of ASCII letters; none for a text with
    /// other letters that have a case, which is looked for the slow way.
    quick: Option<AhoCorasick>,
}

impl Query {
    fn new(text: &str) -> Self {
        let lowered = text.to_lowercase();
        let only_ascii_has_case = lowered
            .chars()
            .all(|char| char.is_ascii() || (char.to_uppercase().eq([char]) && char.to_lowercase().eq([char])));
        let quick = only_ascii_has_case
            .then(|| {
                AhoCorasick::builder()
                    .ascii_case_insensitive(true)
                    .build([lowered.as_bytes()])
                    .ok()
            })
            .flatten();
        Self { lowered, quick }
    }

    /// The first text of yours in an index file's texts that has the
    /// query, and the first of Claude's: of each the line that has it.
    fn search(&self, texts: &[u8]) -> MessageMatch {
        let mut found = MessageMatch::default();
        if self.quick.as_ref().is_some_and(|quick| !quick.is_match(texts)) {
            return found;
        }
        let mut rest = texts;
        while let Some((&whose, after)) = rest.split_first() {
            let Some((length, after)) = after.split_first_chunk::<4>() else {
                break;
            };
            let length = u32::from_le_bytes(*length) as usize;
            let Some((text, after)) = after.split_at_checked(length) else {
                break;
            };
            rest = after;
            let wanted = match whose {
                YOURS => &mut found.yours,
                _ => &mut found.claudes,
            };
            if wanted.is_some() || self.quick.as_ref().is_some_and(|quick| !quick.is_match(text)) {
                continue;
            }
            if let Some(line) = std::str::from_utf8(text)
                .ok()
                .and_then(|text| matching_line(text, &self.lowered))
            {
                *wanted = Some(line);
            }
            if found.yours.is_some() && found.claudes.is_some() {
                break;
            }
        }
        found
    }
}

/// The first line of `text` that has `query`, a text in lower case, in any
/// case; of a very long line, the part around the match.
pub fn matching_line(text: &str, query: &str) -> Option<String> {
    text.lines().find_map(|line| {
        let line = line.trim();
        let lowered = line.to_lowercase();
        let at = lowered.find(query)?;
        if line.chars().count() <= MATCH_CHARS {
            return Some(line.to_string());
        }
        // Lower case can change how many bytes a letter takes, so the
        // place goes from one text to the other as a number of letters.
        let before = lowered.get(..at)?.chars().count();
        Some(
            line.chars()
                .skip(before.saturating_sub(MATCH_LEAD_CHARS))
                .take(MATCH_CHARS)
                .collect(),
        )
    })
}

/// A search of the transcripts in some folders, through their index, which
/// it brings up to date first. [`Self::search_next`] does one transcript,
/// so that as many threads as there are can work at once, and a thread
/// can do something else between two transcripts.
pub struct Search {
    /// Each transcript with its index file.
    files: Vec<(PathBuf, PathBuf)>,
    next: AtomicUsize,
    cancelled: AtomicBool,
    query: Option<Query>,
    found: Mutex<HashMap<String, MessageMatch>>,
    read: Read,
}

impl Search {
    /// A search for `query`, in any case, in the transcripts of `folders`,
    /// whole paths, and of each folder's worktrees, which Claude Code
    /// keeps next to it as `<folder>--claude-worktrees-<name>`; without a
    /// query the index is only brought up to date. A query longer than
    /// [`LONGEST_QUERY`] finds nothing. The index files are in
    /// `index_folder`, see [`index_folder`]. This lists the folders, and
    /// removes the index files of transcripts that are gone, and the
    /// index of each folder of transcripts that is gone from where
    /// `folders` are, as a project's or a worktree's whose transcripts
    /// were removed: its conversations' text stayed in the index
    /// otherwise (review, 2026-11-22).
    pub fn new(index_folder: &Path, folders: &[PathBuf], query: Option<&str>) -> Self {
        let read = Read::default();
        if let Err(error) = private_folder(index_folder) {
            read.index_failed(index_folder, &error);
        }
        let too_long = query.is_some_and(|query| query.chars().count() > LONGEST_QUERY);
        let transcripts = if too_long {
            Vec::new()
        } else {
            transcripts_in(folders)
        };
        let mut index_folders: Vec<PathBuf> = Vec::new();
        let files: Vec<(PathBuf, PathBuf)> = transcripts
            .into_iter()
            .filter_map(|transcript| {
                // A file with another kind of name is no session's: one
                // named with a tab in it came out of `zed-term` as another
                // session's line (review, 2026-11-22).
                let id = transcript.file_stem()?.to_str().filter(|id| is_session_id(id))?;
                let folder = index_folder.join(transcript.parent()?.file_name()?);
                let index = folder.join(id).with_extension("index");
                if !index_folders.contains(&folder) {
                    index_folders.push(folder);
                }
                Some((transcript, index))
            })
            .collect();
        for folder in &index_folders {
            if let Err(error) = private_folder(folder) {
                read.index_failed(folder, &error);
            }
            let Ok(entries) = std::fs::read_dir(folder) else {
                continue;
            };
            for index in entries.flatten().map(|entry| entry.path()) {
                if index.extension().is_some_and(|extension| extension == "index")
                    && !files.iter().any(|(_, wanted)| *wanted == index)
                {
                    // Another search may have removed it already.
                    std::fs::remove_file(index).ok();
                }
            }
        }
        remove_indexes_of_folders_gone(index_folder, folders);
        Self {
            files,
            next: AtomicUsize::new(0),
            cancelled: AtomicBool::new(false),
            query: query.map(Query::new),
            found: Mutex::default(),
            read,
        }
    }

    /// Does the next transcript that no thread has taken. False once there
    /// is none left, or the search was given up.
    pub fn search_next(&self) -> bool {
        if self.cancelled.load(Ordering::Relaxed) {
            return false;
        }
        let Some((transcript, index)) = self.files.get(self.next.fetch_add(1, Ordering::Relaxed))
        else {
            return false;
        };
        // A transcript that can't be read, as one that went meanwhile, is
        // left out.
        let Ok(Indexed::Texts(texts)) = indexed_texts(
            transcript,
            index,
            self.query.is_some(),
            &self.cancelled,
            &self.read,
        ) else {
            return true;
        };
        if let Some(query) = &self.query {
            let found = query.search(&texts);
            if (found.yours.is_some() || found.claudes.is_some())
                && let Some(id) = transcript.file_stem().and_then(|id| id.to_str())
            {
                let mut all = self.found.lock().unwrap_or_else(PoisonError::into_inner);
                let session = all.entry(id.to_string()).or_default();
                if session.yours.is_none() {
                    session.yours = found.yours;
                }
                if session.claudes.is_none() {
                    session.claudes = found.claudes;
                }
            }
        }
        true
    }

    /// Gives the search up: a thread that reads a transcript stops at its
    /// next line, with what it read in the index, and no other transcript
    /// is read.
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }

    /// What was found so far.
    pub fn matches(&self) -> HashMap<String, MessageMatch> {
        self.found
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// What kept the index from being read or written, the first time it
    /// happened: the answer is whole all the same, as the transcripts
    /// were read for it, and the next search reads them again.
    pub fn index_error(&self) -> Option<String> {
        self.read
            .index_error
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub fn transcripts(&self) -> usize {
        self.files.len()
    }

    /// How many bytes of the transcripts were read to bring the index up
    /// to date.
    pub fn transcript_bytes_read(&self) -> u64 {
        self.read.transcript_bytes.load(Ordering::Relaxed)
    }

    /// The size of the index files looked at.
    pub fn index_bytes(&self) -> u64 {
        self.read.index_bytes.load(Ordering::Relaxed)
    }

    /// How many index files started over, as their transcripts were
    /// written anew.
    pub fn started_over(&self) -> usize {
        self.read.started_over.load(Ordering::Relaxed)
    }

    /// How many index files another search, or the reading ahead, held:
    /// they were searched as they were.
    pub fn held_by_others(&self) -> usize {
        self.read.held.load(Ordering::Relaxed)
    }
}

/// Removes the index of each folder of transcripts that is gone. An
/// index folder has the name of its transcripts' folder, and those are
/// next to `folders`: one counts as gone when the folder that holds
/// `folders` can be listed and has none of that name. Only folders right
/// in `index_folder` go, and of them only their index files and the
/// folder once it is empty.
fn remove_indexes_of_folders_gone(index_folder: &Path, folders: &[PathBuf]) {
    let mut parents: Vec<&Path> = folders.iter().filter_map(|folder| folder.parent()).collect();
    parents.sort();
    parents.dedup();
    if parents.is_empty() {
        return;
    }
    // A folder of transcripts that can't be listed for a moment keeps the
    // index of all it holds.
    let mut there: Vec<std::ffi::OsString> = Vec::new();
    for parent in &parents {
        let Ok(entries) = std::fs::read_dir(parent) else {
            return;
        };
        there.extend(entries.flatten().map(|entry| entry.file_name()));
    }
    let Ok(entries) = std::fs::read_dir(index_folder) else {
        return;
    };
    for entry in entries.flatten() {
        if !entry.file_type().is_ok_and(|kind| kind.is_dir()) || there.contains(&entry.file_name())
        {
            continue;
        }
        let folder = entry.path();
        let Ok(indexes) = std::fs::read_dir(&folder) else {
            continue;
        };
        for index in indexes.flatten().map(|index| index.path()) {
            if index.extension().is_some_and(|extension| extension == "index") {
                std::fs::remove_file(index).ok();
            }
        }
        // It stays when something else is in it.
        std::fs::remove_dir(folder).ok();
    }
}

/// The transcripts in `folders` and in their worktrees' folders.
fn transcripts_in(folders: &[PathBuf]) -> Vec<PathBuf> {
    let mut names_by_parent: Vec<(&Path, Vec<&str>)> = Vec::new();
    for folder in folders {
        let (Some(parent), Some(name)) = (
            folder.parent(),
            folder.file_name().and_then(|name| name.to_str()),
        ) else {
            continue;
        };
        match names_by_parent.iter_mut().find(|(known, _)| *known == parent) {
            Some((_, names)) => names.push(name),
            None => names_by_parent.push((parent, vec![name])),
        }
    }
    let mut files = Vec::new();
    for (parent, names) in names_by_parent {
        let Ok(entries) = std::fs::read_dir(parent) else {
            continue;
        };
        for entry in entries.flatten() {
            let entry_name = entry.file_name();
            let Some(entry_name) = entry_name.to_str() else {
                continue;
            };
            let wanted = names.iter().any(|name| {
                entry_name
                    .strip_prefix(name)
                    .is_some_and(|rest| rest.is_empty() || rest.starts_with("--claude-worktrees-"))
            });
            if !wanted {
                continue;
            }
            let Ok(transcripts) = std::fs::read_dir(entry.path()) else {
                continue;
            };
            files.extend(
                transcripts
                    .flatten()
                    .map(|transcript| transcript.path())
                    .filter(|path| path.extension().is_some_and(|extension| extension == "jsonl")),
            );
        }
    }
    files.sort();
    files.dedup();
    files
}

/// What a search found, as `zed-term` prints it for Zed: a line for each
/// line found, with the session's id, `you` or `claude`, and the line as
/// JSON writes a string; and a line that says what kept the index from
/// being read or written, when something did.
pub fn write_answer(matches: &HashMap<String, MessageMatch>, index_error: Option<&str>) -> String {
    let mut text = String::new();
    for (id, found) in matches {
        for (who, line) in [("you", &found.yours), ("claude", &found.claudes)] {
            if let Some(line) = line {
                text.push_str(&format!(
                    "{id}\t{who}\t{}\n",
                    serde_json::Value::String(line.clone())
                ));
            }
        }
    }
    if let Some(error) = index_error {
        text.push_str(&format!(
            "{INDEX_ERROR}\t{}\n",
            serde_json::Value::String(error.to_string())
        ));
    }
    text
}

const INDEX_ERROR: &str = "the index could not be written";

/// What [`write_answer`] wrote: the matches and the index's error. Other
/// lines, as the empty ones `zed-term` prints while it works, say nothing.
pub fn read_answer(output: &[u8]) -> (HashMap<String, MessageMatch>, Option<String>) {
    let mut matches: HashMap<String, MessageMatch> = HashMap::new();
    let mut index_error = None;
    for line in output.split(|byte| *byte == b'\n') {
        let mut parts = line.splitn(3, |byte| *byte == b'\t');
        let (Some(id), Some(who)) = (parts.next(), parts.next()) else {
            continue;
        };
        if id == INDEX_ERROR.as_bytes() {
            index_error = serde_json::from_slice::<String>(who).ok();
            continue;
        }
        let (Ok(id), Some(Ok(found))) = (
            std::str::from_utf8(id),
            parts.next().map(serde_json::from_slice::<String>),
        ) else {
            continue;
        };
        let session = matches.entry(id.to_string()).or_default();
        match who {
            b"you" => session.yours = Some(found),
            b"claude" => session.claudes = Some(found),
            _ => {}
        }
    }
    matches.retain(|_, found| found.yours.is_some() || found.claudes.is_some());
    (matches, index_error)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn typed(text: &str) -> String {
        format!(
            r#"{{"type":"user","cwd":"/work/numbat","message":{{"role":"user","content":"{text}"}},"promptSource":"typed"}}"#
        )
    }

    fn said(text: &str) -> String {
        format!(
            r#"{{"type":"assistant","cwd":"/work/numbat","message":{{"role":"assistant","content":[{{"type":"text","text":"{text}"}}]}}}}"#
        )
    }

    /// A home folder with transcripts and the index of them.
    struct Home {
        home: tempfile::TempDir,
    }

    impl Home {
        fn new() -> Self {
            Self {
                home: tempfile::tempdir().unwrap(),
            }
        }

        fn folder(&self, name: &str) -> PathBuf {
            let folder = self.home.path().join("projects").join(name);
            std::fs::create_dir_all(&folder).unwrap();
            folder
        }

        /// Writes a transcript of whole lines.
        fn write(&self, folder: &str, id: &str, records: &[String]) -> PathBuf {
            let path = self.folder(folder).join(format!("{id}.jsonl"));
            std::fs::write(&path, records.iter().map(|record| format!("{record}\n")).collect::<String>())
                .unwrap();
            path
        }

        fn index(&self) -> PathBuf {
            index_folder(self.home.path())
        }

        fn search_in(&self, folders: &[&str], query: &str) -> (HashMap<String, MessageMatch>, Search) {
            let folders: Vec<PathBuf> = folders.iter().map(|name| self.folder(name)).collect();
            let search = Search::new(&self.index(), &folders, Some(query));
            while search.search_next() {}
            (search.matches(), search)
        }

        fn search(&self, query: &str) -> HashMap<String, MessageMatch> {
            self.search_in(&["-work-app"], query).0
        }
    }

    fn found(yours: Option<&str>, claudes: Option<&str>) -> MessageMatch {
        MessageMatch {
            yours: yours.map(str::to_string),
            claudes: claudes.map(str::to_string),
        }
    }

    fn sessions<const N: usize>(found: [(&str, MessageMatch); N]) -> HashMap<String, MessageMatch> {
        found
            .into_iter()
            .map(|(id, found)| (id.to_string(), found))
            .collect()
    }

    /// The search window shows what Claude wrote, so a record with a tool
    /// call alone, a subagent's reply and a message of yours have no text.
    #[test]
    fn test_reply_text() {
        assert_eq!(
            reply_text(
                br#"{"type":"assistant","message":{"content":[{"type":"thinking","thinking":"hm"},{"type":"text","text":" The limit is 100. "},{"type":"text","text":"Next."}]}}"#
            ),
            Some("The limit is 100. \nNext.".to_string())
        );
        assert_eq!(
            reply_text(
                br#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Write","input":{"content":"the limit","text":"the limit"}}]}}"#
            ),
            None
        );
        assert_eq!(
            reply_text(
                br#"{"type":"assistant","isSidechain":true,"message":{"content":[{"type":"text","text":"The limit"}]}}"#
            ),
            None
        );
        assert_eq!(
            reply_text(br#"{"type":"user","promptSource":"typed","message":{"content":"the limit"}}"#),
            None
        );
        assert_eq!(reply_text(br#"{"type":"assistant","message":{"content":[{"type":"te"#), None);
    }

    /// The folders given, their worktrees' folders next to them, and no
    /// other folder: each session with the first message of yours that
    /// has the word, in any case, and the first text of Claude's.
    #[test]
    fn test_a_search_reads_the_folders_and_their_worktrees() {
        let home = Home::new();
        home.write(
            "-work-app",
            "aaaaaaaa-1",
            &[typed("tell me about the Quokka"), said("Quokka facts")],
        );
        // Only Claude's reply has the word.
        home.write(
            "-work-app",
            "bbbbbbbb-1",
            &[typed("something else"), said("Quokka facts")],
        );
        home.write(
            "-work-app--claude-worktrees-fix",
            "cccccccc-1",
            &[typed("is a quokka a wallaby")],
        );
        home.write("-work-other", "dddddddd-1", &[typed("draw a QUOKKA")]);
        home.write("-work-app-two", "eeeeeeee-1", &[typed("a quokka elsewhere")]);
        std::fs::write(
            home.folder("-work-app").join("notes.txt"),
            typed("a quokka in another file"),
        )
        .unwrap();
        // A transcript's name is its session's id: a file named another
        // way is no session's.
        home.write("-work-app", "x\ty", &[typed("a quokka with a tab in its name")]);
        home.write("-work-app", "notes", &[typed("a quokka in some notes")]);
        let folders = ["-work-app", "-work-other", "-work-empty"];
        assert_eq!(
            home.search_in(&folders, "QuoKKa").0,
            sessions([
                (
                    "aaaaaaaa-1",
                    found(Some("tell me about the Quokka"), Some("Quokka facts"))
                ),
                ("bbbbbbbb-1", found(None, Some("Quokka facts"))),
                ("cccccccc-1", found(Some("is a quokka a wallaby"), None)),
                ("dddddddd-1", found(Some("draw a QUOKKA"), None)),
            ])
        );
        assert_eq!(home.search_in(&folders, "wombat").0, HashMap::new());
    }

    /// What counts as a match: the text of a message of yours and a text
    /// of Claude's. The folder every record names, a tool call, a tool's
    /// result, Claude's thinking and what Claude Code adds to a
    /// conversation don't. The line that has the text comes back, of a
    /// message of any length.
    #[test]
    fn test_a_search_finds_the_text_of_messages() {
        let home = Home::new();
        let tool_call = r#"{"type":"assistant","cwd":"/work/numbat","message":{"role":"assistant","content":[{"type":"tool_use","name":"Write","input":{"file_path":"/tmp/numbat.txt","content":"a numbat","text":"a numbat"}}]}}"#.to_string();
        let text_and_call = r#"{"type":"assistant","message":{"content":[{"type":"text","text":"Writing it."},{"type":"tool_use","name":"Write","input":{"text":"a numbat"}}]}}"#.to_string();
        let tool_result = r#"{"type":"user","cwd":"/work/numbat","message":{"role":"user","content":[{"tool_use_id":"t1","type":"tool_result","content":"wrote a numbat"}]}}"#.to_string();
        let added = r#"{"type":"user","cwd":"/work/numbat","isMeta":true,"message":{"role":"user","content":"a note about the numbat"}}"#.to_string();
        let thinking = r#"{"type":"assistant","cwd":"/work/numbat","message":{"role":"assistant","content":[{"type":"thinking","thinking":"the numbat"}]}}"#.to_string();
        // A request Claude Code keeps in the transcript, with the message
        // in it, and a line as long as its attachments are.
        let request = format!(
            r#"{{"type":"api-request-blob","message":{{"role":"user","content":"about the numbat {}"}}}}"#,
            "x".repeat(70_000)
        );
        // No message has the word.
        home.write(
            "-work-app",
            "aaaaaaaa-1",
            &[
                typed("hello"),
                request.clone(),
                tool_call.clone(),
                tool_result.clone(),
                added,
                thinking,
                said("Done."),
            ],
        );
        // The second message of yours and a later text of Claude's have
        // it, after tool calls that have it too: the index holds no tool
        // call, so any number of them come before the text that is found,
        // where the script of a host without zed-term reads three records.
        home.write(
            "-work-app",
            "bbbbbbbb-1",
            &[
                typed("hello"),
                said("Hi."),
                request,
                tool_call,
                text_and_call.clone(),
                text_and_call.clone(),
                text_and_call.clone(),
                text_and_call,
                tool_result,
                typed(r#"first line\nis \"it\" a Numbat\nor not"#),
                said(r#"A \"NUMBAT\" eats termites."#),
                typed("more about the numbat"),
                said("The numbat again."),
            ],
        );
        // A message of 100 KB on one line.
        let long = format!("{} numbat {}", "x".repeat(100_000), "y".repeat(5_000));
        home.write("-work-app", "cccccccc-1", &[typed(&long)]);
        let found_long = home.search("numbat").remove("cccccccc-1").unwrap().yours.unwrap();
        assert_eq!(found_long.chars().count(), MATCH_CHARS);
        assert_eq!(
            found_long.find("numbat"),
            Some(MATCH_LEAD_CHARS),
            "the part around the match"
        );
        let mut all = home.search("numbat");
        all.remove("cccccccc-1");
        assert_eq!(
            all,
            sessions([(
                "bbbbbbbb-1",
                found(Some("is \"it\" a Numbat"), Some("A \"NUMBAT\" eats termites."))
            )])
        );
        // A quote, as the message has it.
        assert_eq!(
            home.search(r#""it" a numbat"#),
            sessions([("bbbbbbbb-1", found(Some("is \"it\" a Numbat"), None))])
        );
    }

    /// A message you sent while Claude worked, which Claude took into
    /// that turn, has a record of its own shape and counts as yours; one
    /// Claude Code sent itself that way doesn't. A text with a quote, a
    /// backslash or a tab is found: `"hi"`, `c:\users` and a tab between
    /// two words found nothing in a real Zed on 2026-11-22, when a script
    /// looked for the text in the transcript as typed.
    #[test]
    fn test_a_search_finds_queued_messages_and_signs_json_escapes() {
        let home = Home::new();
        home.write(
            "-work-app",
            "aaaaaaaa-1",
            &[
                r#"{"attachment":{"type":"queued_command","prompt":"<task-notification>a wallaby</task-notification>","commandMode":"task-notification","origin":{"kind":"task-notification"}},"type":"attachment"}"#.to_string(),
                r#"{"attachment":{"type":"queued_command","prompt":"and the wallaby too","commandMode":"prompt","origin":{"kind":"human"}},"type":"attachment"}"#.to_string(),
                said(r#"The \"wallaby\" is in C:\\Users\\me, see a\\b and col1\tcol2."#),
            ],
        );
        let claudes = "The \"wallaby\" is in C:\\Users\\me, see a\\b and col1\tcol2.";
        assert_eq!(
            home.search("wallaby too"),
            sessions([("aaaaaaaa-1", found(Some("and the wallaby too"), None))])
        );
        for query in [r#""wallaby""#, r"c:\users", r"A\B", "col1\tcol2"] {
            assert_eq!(
                home.search(query),
                sessions([("aaaaaaaa-1", found(None, Some(claudes)))]),
                "{query:?}"
            );
        }
        assert_eq!(
            home.search("wallaby"),
            sessions([("aaaaaaaa-1", found(Some("and the wallaby too"), Some(claudes)))])
        );
    }

    /// A text in Chinese, and one with letters outside ASCII that have a
    /// case.
    #[test]
    fn test_a_search_finds_text_outside_ascii() {
        let home = Home::new();
        home.write(
            "-work-app",
            "aaaaaaaa-1",
            &[
                typed("这个侧边栏怎么搜索"),
                said("侧边栏的搜索框在列表上面。"),
                typed("ÜBER den Fluss"),
            ],
        );
        assert_eq!(
            home.search("侧边栏"),
            sessions([(
                "aaaaaaaa-1",
                found(Some("这个侧边栏怎么搜索"), Some("侧边栏的搜索框在列表上面。"))
            )])
        );
        assert_eq!(
            home.search("über"),
            sessions([("aaaaaaaa-1", found(Some("ÜBER den Fluss"), None))])
        );
        assert_eq!(home.search("搜索框在"), sessions([(
            "aaaaaaaa-1",
            found(None, Some("侧边栏的搜索框在列表上面。"))
        )]));
    }

    /// A transcript only grows at its end: a search reads what is new,
    /// and nothing of a transcript that is as it was. A last line that is
    /// still being written is read once it is whole.
    #[test]
    fn test_a_search_reads_only_what_is_new() {
        let home = Home::new();
        let first = home.write("-work-app", "aaaaaaaa-1", &[typed("about the numbat"), said("Yes.")]);
        let other = home.write("-work-app", "bbbbbbbb-1", &[typed("nothing"), said("No.")]);
        let size = |path: &Path| std::fs::metadata(path).unwrap().len();
        let (matches, search) = home.search_in(&["-work-app"], "numbat");
        assert_eq!(matches, sessions([("aaaaaaaa-1", found(Some("about the numbat"), None))]));
        assert_eq!(search.transcript_bytes_read(), size(&first) + size(&other));

        // Nothing changed: nothing of the transcripts is read.
        let (matches, search) = home.search_in(&["-work-app"], "numbat");
        assert_eq!(matches.len(), 1);
        assert_eq!(search.transcript_bytes_read(), 0);

        // One grew by a whole line and the start of another.
        let whole = format!("{}\n", said("The numbat is small."));
        let started = typed("and the numbat's tail");
        let (start, end) = started.split_at(40);
        let mut file = OpenOptions::new().append(true).open(&first).unwrap();
        file.write_all(whole.as_bytes()).unwrap();
        file.write_all(start.as_bytes()).unwrap();
        let (matches, search) = home.search_in(&["-work-app"], "numbat");
        assert_eq!(
            matches,
            sessions([(
                "aaaaaaaa-1",
                found(Some("about the numbat"), Some("The numbat is small."))
            )])
        );
        assert_eq!(search.transcript_bytes_read(), (whole.len() + start.len()) as u64);
        assert_eq!(home.search("tail"), HashMap::new());
        // The line's end came.
        file.write_all(format!("{end}\n").as_bytes()).unwrap();
        assert_eq!(
            home.search("tail"),
            sessions([("aaaaaaaa-1", found(Some("and the numbat's tail"), None))])
        );
        assert_eq!(search.started_over(), 0);
    }

    /// A transcript that got shorter, one that was replaced by another
    /// one at its place, and one that is gone: the index follows.
    #[test]
    fn test_the_index_follows_a_transcript_that_was_written_anew() {
        let home = Home::new();
        home.write(
            "-work-app",
            "aaaaaaaa-1",
            &[typed("about the numbat"), said("The numbat is small."), typed("and the quokka")],
        );
        home.write("-work-app", "bbbbbbbb-1", &[typed("the numbat again")]);
        let gone = home.write("-work-app", "cccccccc-1", &[typed("a numbat that goes")]);
        assert_eq!(home.search("numbat").len(), 3);
        assert_eq!(home.search("quokka").len(), 1);

        // Shorter: its last message is gone.
        home.write(
            "-work-app",
            "aaaaaaaa-1",
            &[typed("about the numbat"), said("The numbat is small.")],
        );
        // Another transcript of the same length at the same place.
        home.write("-work-app", "bbbbbbbb-1", &[typed("the wombat again")]);
        std::fs::remove_file(&gone).unwrap();
        let (matches, search) = home.search_in(&["-work-app"], "numbat");
        assert_eq!(
            matches,
            sessions([(
                "aaaaaaaa-1",
                found(Some("about the numbat"), Some("The numbat is small."))
            )])
        );
        assert_eq!(search.started_over(), 2);
        assert_eq!(home.search("quokka"), HashMap::new());
        assert_eq!(home.search("wombat").len(), 1);
        let left: Vec<String> = std::fs::read_dir(home.index().join("-work-app"))
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(left.len(), 2, "the index of the transcript that is gone went: {left:?}");

        // An index file that isn't one starts over too.
        std::fs::write(home.index().join("-work-app/aaaaaaaa-1.index"), "something else").unwrap();
        assert_eq!(home.search("numbat").len(), 1);
    }

    /// A line longer than the limit is passed by, without being held in
    /// memory, and the lines after it are read.
    #[test]
    fn test_a_very_long_line_is_passed_by() {
        let mut reader = std::io::Cursor::new({
            let mut bytes = b"first\n".to_vec();
            bytes.extend(std::iter::repeat_n(b'x', LONGEST_LINE + 10));
            bytes.extend_from_slice(b"\nlast\nunfinished");
            bytes
        });
        let mut line = Vec::new();
        let mut reader = BufReader::with_capacity(READ_BYTES, &mut reader);
        assert!(matches!(read_line(&mut reader, &mut line).unwrap(), (Line::Whole, 6)));
        assert_eq!(line, b"first");
        let (kind, taken) = read_line(&mut reader, &mut line).unwrap();
        assert!(matches!(kind, Line::TooLong));
        assert_eq!(taken as usize, LONGEST_LINE + 11);
        assert!(line.capacity() <= 2 * LONGEST_LINE, "{}", line.capacity());
        assert!(matches!(read_line(&mut reader, &mut line).unwrap(), (Line::Whole, 5)));
        assert_eq!(line, b"last");
        assert!(matches!(read_line(&mut reader, &mut line).unwrap(), (Line::End, 10)));
    }

    /// Two searches at once, as the sidebar's reading ahead and a search:
    /// each transcript is read by one of them, both give the answer, and
    /// the index is whole.
    #[test]
    fn test_two_searches_at_once_read_each_transcript_once() {
        let home = Home::new();
        let mut size = 0;
        for index in 0..40 {
            let path = home.write(
                "-work-app",
                &format!("aaaaaaaa-{index:02}"),
                &[
                    typed(&format!("about the numbat {index} {}", "x".repeat(20_000))),
                    said("The numbat is small."),
                ],
            );
            size += std::fs::metadata(path).unwrap().len();
        }
        let folders = [home.folder("-work-app")];
        let searches: Vec<Search> = (0..4)
            .map(|_| Search::new(&home.index(), &folders, Some("numbat")))
            .collect();
        std::thread::scope(|scope| {
            for search in &searches {
                for _ in 0..2 {
                    scope.spawn(|| while search.search_next() {});
                }
            }
        });
        // A search that came to a transcript another one was reading took
        // what the index had of it by then, which may be nothing.
        let found: Vec<usize> = searches.iter().map(|search| search.matches().len()).collect();
        assert!(found.iter().all(|found| *found <= 40), "{found:?}");
        let read: u64 = searches.iter().map(Search::transcript_bytes_read).sum();
        assert_eq!(read, size, "each transcript was read once");
        let (matches, search) = home.search_in(&["-work-app"], "small");
        assert_eq!(matches.len(), 40);
        assert_eq!(search.transcript_bytes_read(), 0);
    }

    /// A search that was given up reads no further transcript and leaves
    /// the one it is in at its next line, with what it read in the index.
    #[test]
    fn test_a_search_given_up_stops_reading() {
        let home = Home::new();
        for index in 0..5 {
            home.write(
                "-work-app",
                &format!("aaaaaaaa-{index}"),
                &[said("Nothing."), typed("about the numbat")],
            );
        }
        let folders = [home.folder("-work-app")];
        let search = Search::new(&home.index(), &folders, Some("numbat"));
        assert_eq!(search.transcripts(), 5);
        assert!(search.search_next());
        assert_eq!(search.matches().len(), 1);
        let one_transcript = search.transcript_bytes_read();
        search.cancel();
        assert!(!search.search_next());
        assert_eq!(search.transcript_bytes_read(), one_transcript);
        // Inside a transcript: nothing of it is read.
        let (transcript, index) = &search.files[1];
        assert_eq!(
            indexed_texts(transcript, index, true, &search.cancelled, &search.read).unwrap(),
            Indexed::GivenUp
        );
        assert_eq!(search.transcript_bytes_read(), one_transcript);
        assert_eq!(home.search("numbat").len(), 5);
    }

    /// The index is for you alone, as the transcripts are: its folders and
    /// files, also the ones that were there with the rights a usual umask
    /// gives. The index holds the text of your messages and Claude's
    /// answers, and other users of the machine could read it.
    #[cfg(unix)]
    #[test]
    fn test_the_index_is_for_its_owner_alone() {
        use std::os::unix::fs::PermissionsExt as _;
        let home = Home::new();
        home.write("-work-app", "aaaaaaaa-1", &[typed("about the numbat")]);
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        let index_file = home.index().join("-work-app/aaaaaaaa-1.index");
        assert_eq!(home.search("numbat").len(), 1);
        for (path, wanted) in [
            (home.index(), 0o700),
            (home.index().join("-work-app"), 0o700),
            (index_file.clone(), 0o600),
        ] {
            assert_eq!(mode(&path), wanted, "{path:?}");
            // As they were made before 2026-11-22 with a umask of 002.
            let open = if wanted == 0o700 { 0o775 } else { 0o664 };
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(open)).unwrap();
        }
        assert_eq!(home.search("numbat").len(), 1);
        assert_eq!(mode(&home.index()), 0o700);
        assert_eq!(mode(&home.index().join("-work-app")), 0o700);
        assert_eq!(mode(&index_file), 0o600);
    }

    /// When the index can't be written, the search reads the transcripts
    /// for its answer, which is as with an index, and says what went
    /// wrong. In review on 2026-11-22 a search with an index that
    /// couldn't be written found 0 of 64 sessions, and 24 of 64 on a full
    /// disk, with nothing said.
    #[cfg(unix)]
    #[test]
    fn test_a_search_answers_without_an_index_it_cannot_write() {
        use std::os::unix::fs::PermissionsExt as _;
        let home = Home::new();
        for index in 0..10 {
            home.write(
                "-work-app",
                &format!("aaaaaaaa-{index}"),
                &[typed("about the numbat"), said("The numbat is small.")],
            );
        }
        let folder = home.index().join("-work-app");
        let rights = |path: &Path, mode: u32| {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap()
        };
        // No index yet, and its folder can't be written.
        private_folder(&folder).unwrap();
        rights(&folder, 0o500);
        let (matches, search) = home.search_in(&["-work-app"], "numbat");
        assert_eq!(matches.len(), 10);
        let error = search.index_error().expect("the search says that the index wasn't written");
        assert!(error.contains("-work-app"), "{error}");
        // The index is there, and its files can only be read; a
        // transcript grew since.
        rights(&folder, 0o700);
        let (matches, search) = home.search_in(&["-work-app"], "numbat");
        assert_eq!((matches.len(), search.index_error()), (10, None));
        let grown = home.folder("-work-app").join("aaaaaaaa-3.jsonl");
        let mut file = OpenOptions::new().append(true).open(grown).unwrap();
        file.write_all(format!("{}\n", typed("and the quokka")).as_bytes()).unwrap();
        for entry in std::fs::read_dir(&folder).unwrap().flatten() {
            rights(&entry.path(), 0o400);
        }
        let (matches, search) = home.search_in(&["-work-app"], "numbat");
        assert_eq!(matches.len(), 10);
        assert!(search.index_error().is_some());
        let (matches, search) = home.search_in(&["-work-app"], "quokka");
        assert_eq!(matches.len(), 1);
        assert!(search.index_error().is_some());
        // An index file that takes no more bytes, as on a full disk.
        #[cfg(target_os = "linux")]
        {
            for entry in std::fs::read_dir(&folder).unwrap().flatten() {
                std::fs::remove_file(entry.path()).unwrap();
            }
            std::os::unix::fs::symlink("/dev/full", folder.join("aaaaaaaa-5.index")).unwrap();
            let (matches, search) = home.search_in(&["-work-app"], "numbat");
            assert_eq!(matches.len(), 10);
            let error = search.index_error().expect("the full disk is said");
            assert!(error.contains("aaaaaaaa-5.index"), "{error}");
        }
    }

    /// A search never waits for an index file another one holds, as the
    /// reading ahead at the lowest priority, or a reader that was
    /// stopped: it takes what the index file has, and the next search
    /// finds the rest. In review on 2026-11-22 a search behind a stopped
    /// reader didn't answer in 8 s.
    #[test]
    fn test_a_search_does_not_wait_for_an_index_another_one_holds() {
        let home = Home::new();
        let grows = home.write("-work-app", "aaaaaaaa-1", &[typed("about the numbat")]);
        home.write("-work-app", "bbbbbbbb-1", &[said("The numbat is small.")]);
        assert_eq!(home.search("numbat").len(), 2);
        let mut file = OpenOptions::new().append(true).open(&grows).unwrap();
        file.write_all(format!("{}\n", said("And the quokka smiles.")).as_bytes()).unwrap();

        let held = File::open(home.index().join("-work-app/aaaaaaaa-1.index")).unwrap();
        held.lock().unwrap();
        let start = std::time::Instant::now();
        let (matches, search) = home.search_in(&["-work-app"], "numbat");
        assert!(start.elapsed() < std::time::Duration::from_millis(500), "{:?}", start.elapsed());
        assert_eq!(matches.len(), 2, "all that the index had");
        assert_eq!(search.held_by_others(), 1);
        assert_eq!(search.transcript_bytes_read(), 0);
        assert_eq!(home.search("quokka"), HashMap::new(), "what is new waits for the other reader");
        // The reading ahead leaves a held one to its holder.
        let folders = [home.folder("-work-app")];
        let ahead = Search::new(&home.index(), &folders, None);
        while ahead.search_next() {}
        assert_eq!((ahead.held_by_others(), ahead.transcript_bytes_read()), (1, 0));
        drop(held);
        assert_eq!(
            home.search("quokka"),
            sessions([("aaaaaaaa-1", found(None, Some("And the quokka smiles.")))])
        );
    }

    /// A transcript replaced by another one with the same first line and
    /// at least the old length: the bytes the index last covered are
    /// others, and the index starts over. With the first line alone it
    /// kept the old texts for good: found by text that was gone, the new
    /// text not found (review, 2026-11-22).
    #[test]
    fn test_a_transcript_replaced_with_the_same_first_line_starts_over() {
        let home = Home::new();
        let first_line = r#"{"type":"mode","mode":"default","sessionId":"aaaaaaaa-1"}"#.to_string();
        home.write(
            "-work-app",
            "aaaaaaaa-1",
            &[first_line.clone(), typed("about the numbat"), said("The numbat is small.")],
        );
        assert_eq!(home.search("numbat").len(), 1);
        home.write(
            "-work-app",
            "aaaaaaaa-1",
            &[
                first_line,
                typed("about the quokka"),
                said("The quokka smiles, and it is as small."),
                typed("more"),
            ],
        );
        let (matches, search) = home.search_in(&["-work-app"], "quokka");
        assert_eq!(matches.len(), 1);
        assert_eq!(search.started_over(), 1);
        assert_eq!(home.search("numbat"), HashMap::new());
    }

    /// The index of a folder of transcripts that is gone goes too, as a
    /// worktree's or a project's whose transcripts were removed; nothing
    /// else does: not the index of a folder that wasn't asked for, not
    /// one whose transcripts can't be listed right now, and no other
    /// file.
    #[test]
    fn test_the_index_of_a_folder_that_is_gone_goes() {
        let home = Home::new();
        home.write("-work-app", "aaaaaaaa-1", &[typed("about the numbat")]);
        home.write("-work-app--claude-worktrees-fix", "bbbbbbbb-1", &[typed("the numbat's fix")]);
        home.write("-work-other", "cccccccc-1", &[typed("another numbat")]);
        assert_eq!(home.search_in(&["-work-app", "-work-other"], "numbat").0.len(), 3);
        let index_folders = |home: &Home| {
            let mut names: Vec<String> = std::fs::read_dir(home.index())
                .unwrap()
                .flatten()
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            names
        };
        std::fs::write(home.index().join("a-file"), "kept").unwrap();
        std::fs::write(home.index().join("-work-other/notes"), "kept").unwrap();
        assert_eq!(
            index_folders(&home),
            ["-work-app", "-work-app--claude-worktrees-fix", "-work-other", "a-file"]
        );

        // The transcripts' folder can't be listed: every index stays.
        let elsewhere = [home.home.path().join("not-there/-work-app")];
        let search = Search::new(&home.index(), &elsewhere, Some("numbat"));
        while search.search_next() {}
        assert_eq!(index_folders(&home).len(), 4);

        // A worktree's transcripts and a project's are removed. The
        // other project isn't asked for, and keeps its index.
        std::fs::remove_dir_all(home.folder("-work-app--claude-worktrees-fix")).unwrap();
        assert_eq!(home.search("numbat").len(), 1);
        assert_eq!(index_folders(&home), ["-work-app", "-work-other", "a-file"]);
        std::fs::remove_dir_all(home.folder("-work-other")).unwrap();
        assert_eq!(home.search("numbat").len(), 1);
        // Its index files went; the folder stays for the file that is no
        // index.
        assert_eq!(index_folders(&home), ["-work-app", "-work-other", "a-file"]);
        let left: Vec<_> = std::fs::read_dir(home.index().join("-work-other"))
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name())
            .collect();
        assert_eq!(left, ["notes"]);
    }

    /// Damage to an index file's texts, as a wrong length or other bytes
    /// in the middle, starts that index over. In review on 2026-11-22
    /// such a file made the texts behind the damage unfindable for good.
    #[test]
    fn test_a_damaged_index_starts_over() {
        let home = Home::new();
        home.write(
            "-work-app",
            "aaaaaaaa-1",
            &[
                typed("about the numbat"),
                said("The numbat is small."),
                typed("and the quokka"),
                said("The quokka smiles."),
            ],
        );
        let index = home.index().join("-work-app/aaaaaaaa-1.index");
        let damages: [&dyn Fn(&mut Vec<u8>); 4] = [
            // The first text's length.
            &|bytes| bytes[HEADER_BYTES as usize + 1] ^= 0x40,
            // Other bytes in a text.
            &|bytes| bytes[HEADER_BYTES as usize + 8..][..6].copy_from_slice(b"wombat"),
            // The end is missing.
            &|bytes| bytes.truncate(bytes.len() - 5),
            // More at the end than the first line says.
            &|bytes| bytes.extend_from_slice(b"Cgarbage"),
        ];
        for (number, damage) in damages.iter().enumerate() {
            assert_eq!(home.search("quokka").len(), 1);
            let mut bytes = std::fs::read(&index).unwrap();
            damage(&mut bytes);
            std::fs::write(&index, bytes).unwrap();
            let (matches, search) = home.search_in(&["-work-app"], "quokka");
            assert_eq!(
                matches,
                sessions([(
                    "aaaaaaaa-1",
                    found(Some("and the quokka"), Some("The quokka smiles."))
                )]),
                "damage {number}"
            );
            // What comes after the texts the first line names isn't
            // read, and goes with the next text written.
            assert_eq!(search.started_over(), usize::from(number < 3), "damage {number}");
            assert_eq!(home.search("wombat"), HashMap::new());
        }
    }

    /// A text of more than 200 characters is not searched for: a pasted
    /// one of 100,000 characters kept `zed-term` busy for half a minute.
    #[test]
    fn test_a_very_long_text_is_not_searched_for() {
        let home = Home::new();
        let long = "numbat ".repeat(40);
        home.write("-work-app", "aaaaaaaa-1", &[typed(&long)]);
        assert_eq!(home.search(&long[..LONGEST_QUERY]).len(), 1);
        let (matches, search) = home.search_in(&["-work-app"], &long);
        assert_eq!((matches.len(), search.transcripts()), (0, 0));
    }

    /// What `zed-term` prints for Zed comes back as it was found, with
    /// the line breaks, tabs and quotes of a line.
    #[test]
    fn test_matches_go_through_zed_terms_output() {
        let matches = sessions([
            ("aaaaaaaa-1", found(Some("a \"numbat\"\twith a tab"), Some("限流 and a\\b"))),
            ("bbbbbbbb-1", found(None, Some("only Claude's"))),
        ]);
        let output = format!("\n\n{}\nsomething else\n", write_answer(&matches, None));
        assert_eq!(read_answer(output.as_bytes()), (matches.clone(), None));
        let output = write_answer(&matches, Some("/home/me/.cache: No space left on device"));
        assert_eq!(
            read_answer(output.as_bytes()),
            (matches, Some("/home/me/.cache: No space left on device".to_string()))
        );
    }
}
