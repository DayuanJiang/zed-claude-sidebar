//! Shows a session in a terminal laid out the way Claude Code shows it,
//! without starting Claude, and starts Claude with the first message you type
//! there.

use anyhow::Result;
use claude_sessions::{ToolCall, TranscriptItem};
use pulldown_cmark::{Alignment, CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};
use std::path::{Path, PathBuf};
use unicode_width::UnicodeWidthChar as _;

/// Shows the conversation in `$2`, reads a message, and resumes session `$1`
/// with it. `$3` is the color of the hint under the input. zsh's line editor
/// keeps a pasted block of several lines together until you press Enter.
/// Zed's terminal sends a line feed for shift-enter and escape and return for
/// alt-enter, and both add a line, as in Claude. Ctrl-V, which Zed's terminal
/// also sends for cmd-v when the clipboard holds an image, saves the
/// clipboard image, and pasted or dropped image files are copied; both show
/// up as `[Image #N]`, which becomes an `@` mention of the file, so Claude Code
/// attaches the image. `--` keeps a message that starts with `-` from being
/// read as an option.
const PREVIEW_SCRIPT: &str = r##"clear
transcript=$2
# The tab gets its message box right after this starts, which resizes the
# terminal; drawing before that would draw everything again, and the
# conversation would jump. So it waits until the size stays for 0.1 s.
last= same=0
for (( tries = 0; tries < 40 && same < 2; tries++ )); do
  size=$(stty size 2>/dev/null)
  if [[ $size == $last ]]; then (( same++ )); else same=0; fi
  last=$size
  sleep 0.05
done
hint='  Claude starts when you send a message · ctrl+v to paste an image'
hint_color=$3
# The input with its rules and the hint go to the bottom rows, as Claude's
# input row does, where the message box covers them. The conversation's rows
# at this width tell where it ends. (Asking the terminal for the cursor would
# read its answer from the input, and with it a message the box sends
# meanwhile, as while the tab is resized.)
conversation_rows() {
  setopt localoptions extendedglob
  local line plain width rows=0 char col locale=${LC_ALL:-${LC_CTYPE:-$LANG}}
  # Widths need a UTF-8 locale, which the terminal of an app started from
  # the Dock may lack; this one stays in the function.
  local LC_ALL
  for LC_ALL in "$locale" C.UTF-8 en_US.UTF-8; do
    (( ${(m)#${:-中}} == 2 )) && break
  done
  while IFS= read -r line; do
    plain=${line//$'\e'\[[0-9;]#m/}
    width=${(m)#plain}
    if (( width <= COLUMNS || width == ${#plain} )); then
      (( rows += width > COLUMNS ? (width + COLUMNS - 1) / COLUMNS : 1 ))
    else
      # A wide character, as in Chinese, that doesn't fit in the last
      # column goes to the next row, so the row ends a column early.
      (( rows++ )); col=0
      for char in ${(s::)plain}; do
        (( col + ${(m)#char} > COLUMNS )) && { (( rows++ )); col=0 }
        (( col += ${(m)#char} ))
      done
    fi
  done < $transcript
  print $rows
}
to_bottom() {
  local rows=$(conversation_rows) lines=1 hex=${hint_color#\#}
  (( ${#hint} < COLUMNS )) ||
    lines=$(print -r -- ${hint/ · /$'\n'  } | fold -s -w $(( COLUMNS - 1 )) | wc -l)
  local rule=$(( LINES - 2 - lines ))
  (( rule > 1 && rows + 1 < rule )) && print -n "\e[${rule};1H"
  printf '\e[38;2;%d;%d;%dm%s\e[0m\n' 0x${hex[1,2]} 0x${hex[3,4]} 0x${hex[5,6]} \
    ${(l:$(( COLUMNS - 1 ))::─:)}
  return 0
}
/bin/cat -- $transcript
to_bottom
zmodload zsh/zle
image_dir=${0:h}/images
images=()
add_line() { LBUFFER+=$'\n' }
add_image() {
  images+=$1
  [[ -z $LBUFFER || $LBUFFER == *[[:space:]] ]] || LBUFFER+=' '
  LBUFFER+="[Image #${#images}] "
}
paste_image() {
  local file=$image_dir/$$-$(( ${#images} + 1 )).png
  if /usr/bin/osascript -e 'set png_data to (the clipboard as «class PNGf»)' \
      -e "set fp to open for access POSIX file \"$file\" with write permission" \
      -e 'write png_data to fp' -e 'close access fp' >/dev/null 2>&1; then
    add_image $file
  else
    zle -M 'No image found in the clipboard'
  fi
}
paste_text() {
  local text word file
  zle .bracketed-paste text
  local -a words=(${(Q)${(z)text}})
  (( ${#words} )) || { LBUFFER+=$text; return }
  for word in $words; do
    [[ ${(L)word} == *.(png|jpg|jpeg|gif|webp) && -f $word ]] || { LBUFFER+=$text; return }
  done
  for word in $words; do
    file=$image_dir/$$-$(( ${#images} + 1 )).${(L)word:e}
    /bin/cp -- $word $file && add_image $file
  done
}
hint_columns=
show_hint() {
  if (( COLUMNS != hint_columns )); then
    hint_columns=$COLUMNS
    local text=$hint
    # A narrow tab shows the hint's two parts on rows of their own.
    (( ${#hint} < COLUMNS )) ||
      text=$(print -r -- ${hint/ · /$'\n'  } | fold -s -w $(( COLUMNS - 1 )))
    hint_rows=${(l:$(( COLUMNS - 1 ))::─:)}$'\n'$text
  fi
  POSTDISPLAY=$'\n'$hint_rows
  region_highlight=("${#BUFFER} $(( ${#BUFFER} + ${#POSTDISPLAY} )) fg=$hint_color")
}
hide_hint() { POSTDISPLAY= }
redraw_hint() { show_hint; zle -R }
# zsh redraws the input when the tab is resized, but runs no hook for it, and
# the terminal rewraps the rows under the input, which leaves pieces of the
# old ones behind. So the whole screen is drawn again.
TRAPWINCH() {
  zle || return 0
  zle -I
  print -n '\e[H\e[2J\e[3J'
  /bin/cat -- $transcript
  to_bottom
  zle redraw_hint
  return 0
}
zle -N add_line
zle -N paste_image
zle -N redraw_hint
zle -N bracketed-paste paste_text
zle -N zle-line-init show_hint
zle -N zle-line-pre-redraw show_hint
zle -N zle-line-finish hide_hint
bindkey '^J' add_line
bindkey '^[^M' add_line
bindkey '^V' paste_image
# Back here when Claude didn't start, for the message again.
while true; do
  message=
  while [[ $message != *[^[:space:]]* ]]; do
    message=
    vared -p '❯ ' -c message || exit
  done
  # The sidebar tells by this title that the preview starts its session, also
  # while `claude --bg` runs, and that it shows no conversation of before.
  print -n '\e]0;claude\a'
  for (( i = 1; i <= ${#images}; i++ )); do
    message=${message//"[Image #$i]"/@$images[i]}
  done
  # Where the sidebar's `zed-term` is (the sidebar names it, the launcher
  # and the attach script), the session starts as a plain Claude that
  # `zed-term` keeps, as a click on a session that doesn't run starts it on
  # an SSH host (`attach.sh open <id> take`, since 2026-11-26). That takes
  # no message, so the box sends it once Claude's input row shows, as for a
  # background session Claude Code still has, below.
  if [[ -n $ZED_TERM_KEEPER && -n $ZED_CLAUDE_LAUNCH && -f $ZED_CLAUDE_ATTACH ]]; then
    print 'Claude starts; your message goes once it shows.' | fold -s -w $COLUMNS
    [[ -x /usr/bin/pbcopy ]] && print -rn -- $message | /usr/bin/pbcopy
    sleep 0.5
    print -n '\e]0;claude preview: attach\a'
    exec sh $ZED_CLAUDE_ATTACH open "$1" take
  fi
  # Claude runs in the background, so other terminals can attach to it too. A
  # background session Claude Code still knows, running or stopped, opens with
  # `claude attach`, which starts a stopped one again, while resuming it would
  # start a copy. `claude attach` takes the id Claude Code gave the background
  # session when it started, which stays when `/clear` moves on to a new
  # session id. Such a job is listed under the conversation it started with,
  # so its state file, which names the conversation it shows now, decides
  # first, as in attach.sh.
  agents=$(claude agents --json --all 2>/dev/null | tr -d ' \n' | sed 's/},{/}\
{/g')
  job=
  for file in $HOME/.claude/jobs/*/state.json(N); do
    grep -q '"resumeSessionId": *"'"$1"'"' $file || continue
    if print -r -- $agents | grep "\"id\":\"${file:h:t}\"" | grep -q '"kind":"background"'; then
      job=${file:h:t}
      break
    fi
  done
  if [[ -z $job ]]; then
    for candidate in $(print -r -- $agents | grep "\"sessionId\":\"$1\"" |
        grep '"kind":"background"' | sed -n 's/.*[{,]"id":"\([^"]*\)".*/\1/p'); do
      file=$HOME/.claude/jobs/$candidate/state.json
      [[ -f $file ]] && ! grep -q '"resumeSessionId": *"'"$1"'"' $file && continue
      job=$candidate
      break
    done
  fi
  if [[ -n $job ]]; then
    # `claude attach` doesn't take a message. The tab's message box sends it
    # again once Claude's input row shows: it tells so by this title, which
    # lasts until Claude gives its own (`PREVIEW_ATTACH_TITLE`), and by the
    # note, which `claude attach` covers soon (`PREVIEW_ATTACH_NOTE`). The
    # clipboard keeps the message for a message typed into the terminal
    # itself.
    print 'Claude Code still has this session in the background, so it opens there; your message goes once it shows.' |
      fold -s -w $COLUMNS
    [[ -x /usr/bin/pbcopy ]] && print -rn -- $message | /usr/bin/pbcopy
    sleep 0.5
    print -n '\e]0;claude preview: attach\a'
    exec claude attach $job
  fi
  if print -r -- $agents | grep -q "\"id\":\"${1[1,8]}\""; then
    # Another job has the id Claude Code would give this conversation (it ran
    # `/clear`), and resuming in the background would start a copy under a new
    # id. In this terminal it resumes under its own id. The message box tells
    # by this title that Claude got the message.
    print -n '\e]0;claude preview: sent\a'
    exec claude --dangerously-skip-permissions --resume "$1" -- "$message"
  fi
  # `claude --bg` starts the session with the message, which takes a few
  # seconds; from now the message box counts it as sent, so a quit or a
  # closed tab meanwhile doesn't keep it as the draft, which would send it
  # twice. A failure titles the tab "not started" below, which brings the
  # message back into the box.
  print -n '\e]0;claude preview: sent\a'
  output=$(claude --bg --dangerously-skip-permissions --resume "$1" -- "$message" 2>&1)
  if [[ $output == *'not trusted'* ]]; then
    # Claude Code runs nothing in the background in a folder it doesn't trust,
    # and trusts the home folder one session at a time. In this terminal it
    # can ask, and the session works as it did before.
    exec claude --dangerously-skip-permissions --resume "$1" -- "$message"
  fi
  if [[ $output != *backgrounded* ]]; then
    print -r -- "Claude couldn't start in the background: $output"
    # The message box puts the message back in its box when it reads this
    # title, and its next Enter brings it here again.
    print -n '\e]0;claude preview: not started\a'
    continue
  fi
  short=$(print -r -- "$output" | sed -n 's/.*backgrounded[^0-9a-f]*\([0-9a-f]\{8\}\).*/\1/p' | head -n 1)
  [[ -n $short ]] || short=${1[1,8]}
  exec claude attach $short
done
"##;

/// The hint under the preview's input row, as the script shows it.
const HINT: &str = "  Claude starts when you send a message · ctrl+v to paste an image";

/// The rows the preview's input takes at the bottom of a terminal `columns`
/// wide: its rule, its row, the rule under it and the hint, which a narrow
/// tab folds the way the script does (`fold -s -w COLUMNS-1` of each part).
/// The message box hides them.
pub(crate) fn input_rows(columns: usize) -> usize {
    let hint_rows = if HINT.chars().count() < columns {
        1
    } else {
        HINT.replacen(" · ", "\n  ", 1)
            .lines()
            .map(|part| folded_rows(part, columns.saturating_sub(1).max(1)))
            .sum()
    };
    3 + hint_rows
}

/// How many rows `fold -s -w width` makes of `line`: it breaks after the
/// last space that fits, or at the width when none does.
fn folded_rows(line: &str, width: usize) -> usize {
    let chars: Vec<char> = line.chars().collect();
    let mut start = 0;
    let mut rows = 1;
    while chars.len() - start > width {
        let fits = &chars[start..start + width];
        start += fits
            .iter()
            .rposition(|char| *char == ' ')
            .map_or(width, |space| space + 1);
        rows += 1;
    }
    rows
}

type Rgb = (u8, u8, u8);

/// Colors from Claude Code's light and dark themes.
#[derive(Clone, Copy)]
struct Palette {
    gray: Rgb,
    green: Rgb,
    red: Rgb,
    blue: Rgb,
    user_background: Rgb,
}

const LIGHT: Palette = Palette {
    gray: (102, 102, 102),
    green: (44, 122, 57),
    red: (171, 43, 63),
    blue: (87, 105, 247),
    user_background: (240, 240, 240),
};

const DARK: Palette = Palette {
    gray: (153, 153, 153),
    green: (78, 186, 101),
    red: (255, 107, 128),
    blue: (177, 185, 249),
    user_background: (55, 55, 55),
};

pub struct Preview {
    session_id: String,
    title: String,
    cwd: PathBuf,
    items: Vec<TranscriptItem>,
    earlier: usize,
    palette: Palette,
}

impl Preview {
    pub fn read(
        session_id: String,
        title: String,
        cwd: PathBuf,
        transcript: &Path,
        dark: bool,
    ) -> Result<Self> {
        let (items, earlier) = claude_sessions::read_transcript_tail(transcript, 40)?;
        Ok(Self {
            session_id,
            title,
            cwd,
            items,
            earlier,
            palette: if dark { DARK } else { LIGHT },
        })
    }

    /// Writes the conversation laid out for a terminal `columns` wide and the
    /// script that shows it, and returns the command that runs the script.
    pub fn write(&self, columns: usize) -> Result<String> {
        // The id goes into a command line.
        anyhow::ensure!(
            crate::remote::is_session_id(&self.session_id),
            "{} is not a session id",
            self.session_id
        );
        let dir = std::env::temp_dir().join("zed-claude-preview");
        std::fs::create_dir_all(dir.join("images"))?;
        let script = dir.join("preview.sh");
        crate::write_shell_file(&script, PREVIEW_SCRIPT)?;
        let text = dir.join(format!("{}.txt", self.session_id));
        crate::write_shell_file(&text, &self.text(columns.max(20)))?;
        let (red, green, blue) = self.palette.gray;
        // Zed names a terminal's program after its first argument, and
        // gives none for a path, so the sidebar could not tell a preview.
        Ok(format!(
            "zsh -f '{}' '{}' '{}' '#{red:02x}{green:02x}{blue:02x}'",
            script.display(),
            self.session_id,
            text.display()
        ))
    }

    fn text(&self, columns: usize) -> String {
        let palette = self.palette;
        let plain = Style::default();
        let gray = Style::color(palette.gray);
        let mut out = String::new();
        push_rows(
            &mut out,
            wrap(&Line::new(styled(&self.title, BOLD)), columns),
        );
        if self.earlier > 0 {
            out.push('\n');
            let earlier = format!("… {} earlier messages and tool calls", self.earlier);
            push_rows(&mut out, wrap(&Line::new(styled(&earlier, gray)), columns));
        }
        // The last reply is often the conclusion you came back for.
        let last_reply = self
            .items
            .iter()
            .rposition(|item| matches!(item, TranscriptItem::Claude(_)));
        let mut ix = 0;
        while let Some(item) = self.items.get(ix) {
            ix += 1;
            match item {
                TranscriptItem::You(message) => {
                    out.push('\n');
                    let lines = message
                        .lines()
                        .map(|line| Line::new(styled(line, plain)))
                        .collect();
                    let lines = indent(lines, &styled("❯ ", gray), &styled("  ", plain));
                    let mut rows = wrap_rows(&lines, columns, 6, gray);
                    for row in &mut rows {
                        let padding = columns.saturating_sub(width(row));
                        row.extend(std::iter::repeat_n((' ', plain), padding));
                        for (_, style) in row.iter_mut() {
                            style.background = Some(palette.user_background);
                        }
                    }
                    push_rows(&mut out, rows);
                }
                TranscriptItem::Claude(message) => {
                    out.push('\n');
                    let lines = Markdown::new(palette, columns.saturating_sub(2)).render(message);
                    let lines = indent(lines, &styled("⏺ ", plain), &styled("  ", plain));
                    let max_rows = if Some(ix - 1) == last_reply {
                        usize::MAX
                    } else {
                        12
                    };
                    push_rows(&mut out, wrap_rows(&lines, columns, max_rows, gray));
                }
                TranscriptItem::Tool(call) => {
                    out.push('\n');
                    match lookup(call) {
                        // Claude Code folds a run of reads and searches into one line.
                        Some(kind) => {
                            let mut counts = [0; 2];
                            counts[kind] += 1;
                            while let Some(TranscriptItem::Tool(next)) = self.items.get(ix)
                                && let Some(kind) = lookup(next)
                            {
                                counts[kind] += 1;
                                ix += 1;
                            }
                            let line = Line {
                                first: styled("  ", plain),
                                rest: styled("  ", plain),
                                text: lookup_summary(counts, gray),
                            };
                            push_rows(&mut out, wrap(&line, columns));
                        }
                        None => self.push_tool(&mut out, call, columns),
                    }
                }
                TranscriptItem::Interrupted => {
                    let line = Line {
                        first: styled("  ⎿  ", gray),
                        rest: styled("     ", gray),
                        text: styled("Interrupted · What should Claude do instead?", gray),
                    };
                    push_rows(&mut out, wrap(&line, columns));
                }
            }
        }
        // The script draws the input under this empty row.
        out.push('\n');
        out
    }

    /// `⏺ Name(detail)`, and under it what the tool returned.
    fn push_tool(&self, out: &mut String, call: &ToolCall, columns: usize) {
        let plain = Style::default();
        let (name, detail) = self.tool_title(call);
        let marker = match &call.result {
            Some(result) if result.is_error => self.palette.red,
            Some(_) => self.palette.green,
            None => self.palette.gray,
        };
        let mut text = styled(&name, BOLD);
        let name_width = width(&text);
        if !detail.is_empty() {
            text.extend(styled(&format!("({detail})"), plain));
        }
        // Wrapped details line up after the name, unless a long name would
        // leave them too little room.
        let header = Line {
            first: styled("⏺ ", Style::color(marker)),
            rest: styled(&" ".repeat((2 + name_width).min(columns / 2)), plain),
            text,
        };
        push_rows(out, wrap(&header, columns));
        let gray = Style::color(self.palette.gray);
        let lines = indent(
            self.tool_output(call),
            &styled("  ⎿  ", gray),
            &styled("     ", plain),
        );
        push_rows(out, lines.iter().flat_map(|line| wrap(line, columns)));
    }

    /// The name Claude Code shows for a tool call, and what goes in
    /// parentheses after it.
    fn tool_title(&self, call: &ToolCall) -> (String, String) {
        let input = &call.input;
        let text = |key: &str| input[key].as_str().unwrap_or_default();
        let (name, detail) = match call.name.as_str() {
            "Bash" => ("Bash", text("command").to_string()),
            "Edit" | "MultiEdit" => ("Update", self.relative(text("file_path"))),
            "Write" => ("Write", self.relative(text("file_path"))),
            "NotebookEdit" => ("Edit Notebook", self.relative(text("notebook_path"))),
            "WebFetch" => ("Fetch", text("url").to_string()),
            "WebSearch" => ("Web Search", format!("\"{}\"", text("query"))),
            "Agent" | "Task" => ("Agent", text("description").to_string()),
            "Skill" => ("Skill", text("skill").to_string()),
            "TodoWrite" => ("Update Todos", String::new()),
            name => {
                let name = match name
                    .strip_prefix("mcp__")
                    .and_then(|name| name.split_once("__"))
                {
                    Some((server, tool)) => format!("{server} - {tool} (MCP)"),
                    None => name.to_string(),
                };
                let arguments = input
                    .as_object()
                    .into_iter()
                    .flatten()
                    .map(|(key, value)| match value {
                        serde_json::Value::String(value) => format!("{key}: \"{value}\""),
                        value => format!("{key}: {value}"),
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                return (name, shorten(&arguments));
            }
        };
        (name.to_string(), shorten(&detail))
    }

    /// The lines Claude Code shows after `⎿` under a tool call.
    fn tool_output(&self, call: &ToolCall) -> Vec<Line> {
        let plain = Style::default();
        let gray = Style::color(self.palette.gray);
        let Some(result) = &call.result else {
            return Vec::new();
        };
        let input = &call.input;
        if result.is_error {
            let message = result
                .text
                .replace("<tool_use_error>", "")
                .replace("</tool_use_error>", "");
            let message = if message.starts_with("Error") {
                message
            } else {
                format!("Error: {message}")
            };
            return first_lines(&message, 10, Style::color(self.palette.red));
        }
        match call.name.as_str() {
            "Edit" | "MultiEdit" => {
                let (added, removed) = changed_lines(input);
                let mut text = Text::new();
                for (count, verb) in [(added, "Added"), (removed, "removed")] {
                    if count == 0 {
                        continue;
                    }
                    if text.is_empty() {
                        text.extend(styled(&capitalize(verb), plain));
                    } else {
                        text.extend(styled(&format!(", {verb}"), plain));
                    }
                    text.extend(styled(" ", plain));
                    text.extend(styled(&count.to_string(), BOLD));
                    text.extend(styled(if count == 1 { " line" } else { " lines" }, plain));
                }
                if text.is_empty() {
                    text = styled("Updated", plain);
                }
                vec![Line::new(text)]
            }
            "Write" => {
                let count = input["content"]
                    .as_str()
                    .unwrap_or_default()
                    .lines()
                    .count();
                let mut text = styled("Wrote ", plain);
                text.extend(styled(&count.to_string(), BOLD));
                text.extend(styled(
                    if count == 1 {
                        " line to "
                    } else {
                        " lines to "
                    },
                    plain,
                ));
                text.extend(styled(
                    &self.relative(input["file_path"].as_str().unwrap_or_default()),
                    BOLD,
                ));
                vec![Line::new(text)]
            }
            "Agent" | "Task" => {
                let done = if result.text.starts_with("Async agent launched") {
                    "Running in the background"
                } else {
                    "Done"
                };
                vec![Line::new(styled(done, plain))]
            }
            "TodoWrite" => input["todos"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|todo| {
                    let (mark, style) = match todo["status"].as_str() {
                        Some("completed") => (
                            "☒ ",
                            Style {
                                strikethrough: true,
                                ..gray
                            },
                        ),
                        Some("in_progress") => ("◼ ", BOLD),
                        _ => ("☐ ", plain),
                    };
                    Line {
                        first: styled(mark, style),
                        rest: styled("  ", plain),
                        text: styled(todo["content"].as_str().unwrap_or_default(), style),
                    }
                })
                .collect(),
            _ if result.text.trim().is_empty() => vec![Line::new(styled("(No output)", gray))],
            _ => first_lines(&result.text, 3, plain),
        }
    }

    /// `path` relative to the session's folder when it is inside it.
    fn relative(&self, path: &str) -> String {
        match Path::new(path).strip_prefix(&self.cwd) {
            Ok(relative) => relative.display().to_string(),
            Err(_) => path.to_string(),
        }
    }
}

/// Reads and searches, which Claude Code counts instead of listing:
/// `Some(0)` for a search, `Some(1)` for a read.
fn lookup(call: &ToolCall) -> Option<usize> {
    match call.name.as_str() {
        "Grep" | "Glob" => Some(0),
        "Read" => Some(1),
        _ => None,
    }
}

/// "Searched for 2 patterns, read 3 files", with the numbers in bold.
fn lookup_summary(counts: [usize; 2], gray: Style) -> Text {
    let mut text = Text::new();
    let kinds = [
        ("Searched for", "pattern", "patterns"),
        ("Read", "file", "files"),
    ];
    for (count, (verb, one, many)) in counts.into_iter().zip(kinds) {
        if count == 0 {
            continue;
        }
        if text.is_empty() {
            text.extend(styled(verb, gray));
        } else {
            text.extend(styled(&format!(", {}", verb.to_lowercase()), gray));
        }
        text.extend(styled(" ", gray));
        text.extend(styled(&count.to_string(), Style { bold: true, ..gray }));
        text.extend(styled(
            &format!(" {}", if count == 1 { one } else { many }),
            gray,
        ));
    }
    text
}

/// Lines an edit added and removed, leaving out the lines at its start and
/// end that stayed the same.
fn changed_lines(input: &serde_json::Value) -> (usize, usize) {
    let edits = match input["edits"].as_array() {
        Some(edits) => edits.iter().collect(),
        None => vec![input],
    };
    edits.into_iter().fold((0, 0), |(added, removed), edit| {
        let old: Vec<&str> = edit["old_string"]
            .as_str()
            .unwrap_or_default()
            .lines()
            .collect();
        let new: Vec<&str> = edit["new_string"]
            .as_str()
            .unwrap_or_default()
            .lines()
            .collect();
        let same_start = old.iter().zip(&new).take_while(|(a, b)| a == b).count();
        let same_end = old[same_start..]
            .iter()
            .rev()
            .zip(new[same_start..].iter().rev())
            .take_while(|(a, b)| a == b)
            .count();
        (
            added + new.len() - same_start - same_end,
            removed + old.len() - same_start - same_end,
        )
    })
}

/// The first `max` lines of `text`, and how many more there are.
fn first_lines(text: &str, max: usize, style: Style) -> Vec<Line> {
    let all: Vec<&str> = text.trim_matches('\n').trim_end().lines().collect();
    let mut lines: Vec<Line> = all
        .iter()
        .take(max)
        .map(|line| Line::new(styled(line, style)))
        .collect();
    if all.len() > max {
        let more = format!("… +{} lines", all.len() - max);
        lines.push(Line::new(styled(&more, DIM)));
    }
    lines
}

/// The first line of `text`, cut to a length that fits on about two rows.
fn shorten(text: &str) -> String {
    let text = text.trim();
    let mut short: String = text
        .lines()
        .next()
        .unwrap_or_default()
        .chars()
        .take(160)
        .collect();
    if short.len() < text.len() {
        short.push('…');
    }
    short
}

fn capitalize(text: &str) -> String {
    let mut chars = text.chars();
    chars
        .next()
        .map(|first| first.to_uppercase().chain(chars).collect())
        .unwrap_or_default()
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Style {
    bold: bool,
    dim: bool,
    italic: bool,
    underline: bool,
    strikethrough: bool,
    color: Option<Rgb>,
    background: Option<Rgb>,
}

const PLAIN: Style = Style {
    bold: false,
    dim: false,
    italic: false,
    underline: false,
    strikethrough: false,
    color: None,
    background: None,
};
const BOLD: Style = Style {
    bold: true,
    ..PLAIN
};
const DIM: Style = Style { dim: true, ..PLAIN };

impl Style {
    fn color(color: Rgb) -> Self {
        Style {
            color: Some(color),
            ..Style::default()
        }
    }

    /// The escape sequence that switches the terminal to this style.
    fn escape(self) -> String {
        let mut codes = vec!["0".to_string()];
        for (on, code) in [
            (self.bold, "1"),
            (self.dim, "2"),
            (self.italic, "3"),
            (self.underline, "4"),
            (self.strikethrough, "9"),
        ] {
            if on {
                codes.push(code.to_string());
            }
        }
        if let Some((red, green, blue)) = self.color {
            codes.push(format!("38;2;{red};{green};{blue}"));
        }
        if let Some((red, green, blue)) = self.background {
            codes.push(format!("48;2;{red};{green};{blue}"));
        }
        format!("\x1b[{}m", codes.join(";"))
    }
}

/// Text with a style for each character.
type Text = Vec<(char, Style)>;

/// `text` in `style`, without control characters, so text from a transcript
/// can't send escape sequences to the terminal.
fn styled(text: &str, style: Style) -> Text {
    let mut result = Text::new();
    for c in text.chars() {
        if c == '\t' {
            result.extend([(' ', style); 4]);
        } else if !c.is_control() {
            result.push((c, style));
        }
    }
    result
}

fn width(text: &[(char, Style)]) -> usize {
    text.iter().map(|(c, _)| c.width().unwrap_or(0)).sum()
}

fn is_wide(c: char) -> bool {
    c.width() == Some(2)
}

/// A line of text, and what goes before it: `first` on its first row and
/// `rest` on the rows it wraps onto.
#[derive(Debug, Default)]
struct Line {
    first: Text,
    rest: Text,
    text: Text,
}

impl Line {
    fn new(text: Text) -> Self {
        Line {
            text,
            ..Line::default()
        }
    }
}

/// Puts `marker` before the first line and `rest` before every other row.
fn indent(lines: Vec<Line>, marker: &Text, rest: &Text) -> Vec<Line> {
    lines
        .into_iter()
        .enumerate()
        .map(|(ix, line)| Line {
            first: [if ix == 0 { marker } else { rest }.as_slice(), &line.first].concat(),
            rest: [rest.as_slice(), &line.rest].concat(),
            text: line.text,
        })
        .collect()
}

/// Breaks `line` into rows at most `columns` wide, after a space or next to a
/// wide character such as Chinese, which needs no spaces between words.
fn wrap(line: &Line, columns: usize) -> Vec<Text> {
    let mut rows = Vec::new();
    let mut row = line.first.clone();
    let mut start = row.len();
    for &(c, style) in &line.text {
        if width(&row) + c.width().unwrap_or(0) > columns && row.len() > start {
            let split = (start + 1..=row.len())
                .rev()
                .find(|&ix| {
                    let before = row[ix - 1].0;
                    let after = row.get(ix).map_or(c, |(after, _)| *after);
                    before == ' ' || is_wide(before) || is_wide(after)
                })
                .unwrap_or(row.len());
            let carried = row.split_off(split);
            while row.len() > start && row.last().is_some_and(|(c, _)| *c == ' ') {
                row.pop();
            }
            rows.push(row);
            row = line.rest.clone();
            start = row.len();
            row.extend(carried.into_iter().skip_while(|(c, _)| *c == ' '));
        }
        row.push((c, style));
    }
    rows.push(row);
    rows
}

/// Wraps `lines` for the terminal and keeps the first `max_rows` rows.
fn wrap_rows(lines: &[Line], columns: usize, max_rows: usize, gray: Style) -> Vec<Text> {
    let mut rows: Vec<Text> = lines.iter().flat_map(|line| wrap(line, columns)).collect();
    if rows.len() > max_rows {
        let more = format!("  … {} more lines", rows.len() - max_rows);
        rows.truncate(max_rows);
        rows.push(styled(&more, gray));
    }
    rows
}

fn push_rows(out: &mut String, rows: impl IntoIterator<Item = Text>) {
    for row in rows {
        let mut current = Style::default();
        for (c, style) in row {
            if style != current {
                out.push_str(&style.escape());
                current = style;
            }
            out.push(c);
        }
        if current != Style::default() {
            out.push_str("\x1b[0m");
        }
        out.push('\n');
    }
}

/// Lays out Markdown the way Claude Code does in the terminal.
struct Markdown {
    palette: Palette,
    width: usize,
    lines: Vec<Line>,
    text: Text,
    /// Inline styles in effect, innermost last.
    styles: Vec<Style>,
    /// The block quotes and list items around the text, outermost first.
    containers: Vec<Container>,
    /// The number of the next item of each list around the text, or `None`
    /// for a bulleted list.
    lists: Vec<Option<u64>>,
    table: Option<Table>,
    image_url: Option<String>,
}

enum Container {
    Quote,
    /// A list item, with its bullet or number until its first line is out.
    Item {
        marker: Option<String>,
        width: usize,
    },
}

struct Table {
    alignments: Vec<Alignment>,
    /// The header row first.
    rows: Vec<Vec<Text>>,
}

impl Markdown {
    fn new(palette: Palette, width: usize) -> Self {
        Markdown {
            palette,
            width,
            lines: Vec::new(),
            text: Text::new(),
            styles: Vec::new(),
            containers: Vec::new(),
            lists: Vec::new(),
            table: None,
            image_url: None,
        }
    }

    fn render(mut self, source: &str) -> Vec<Line> {
        let options =
            Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS;
        for event in Parser::new_ext(source, options) {
            match event {
                Event::Start(tag) => self.start(tag),
                Event::End(tag) => self.end(tag),
                Event::Text(text)
                | Event::Html(text)
                | Event::InlineHtml(text)
                | Event::InlineMath(text)
                | Event::DisplayMath(text) => self.push_text(&text),
                Event::Code(code) => {
                    let style = Style {
                        color: Some(self.palette.blue),
                        ..self.style()
                    };
                    self.text.extend(styled(&code, style));
                }
                // Claude Code keeps the line breaks of a paragraph.
                Event::SoftBreak | Event::HardBreak => self.end_line(),
                Event::Rule => {
                    self.start_block();
                    self.push_text("---");
                    self.flush();
                }
                Event::TaskListMarker(done) => self.push_text(if done { "[x] " } else { "[ ] " }),
                Event::FootnoteReference(name) => self.push_text(&format!("[^{name}]")),
            }
        }
        self.flush();
        self.lines
    }

    fn start(&mut self, tag: Tag) {
        match tag {
            Tag::Paragraph | Tag::HtmlBlock => self.start_block(),
            Tag::Heading { level, .. } => {
                self.start_block();
                self.styles.push(if level == HeadingLevel::H1 {
                    Style {
                        italic: true,
                        underline: true,
                        ..BOLD
                    }
                } else {
                    BOLD
                });
            }
            Tag::BlockQuote(_) => {
                self.start_block();
                self.containers.push(Container::Quote);
                self.styles.push(Style {
                    italic: true,
                    ..Style::default()
                });
            }
            Tag::CodeBlock(kind) => {
                self.start_block();
                // Claude Code highlights code in a known language and colors
                // the rest.
                self.styles.push(match kind {
                    CodeBlockKind::Fenced(language) if language.is_empty() => {
                        Style::color(self.palette.blue)
                    }
                    _ => Style::default(),
                });
            }
            Tag::List(start) => {
                self.start_block();
                self.lists.push(start);
            }
            Tag::Item => {
                self.flush();
                let marker = match self.lists.last_mut() {
                    Some(Some(number)) => {
                        *number += 1;
                        format!("{}.", *number - 1)
                    }
                    _ => "-".to_string(),
                };
                let width = marker.len() + 1;
                self.containers.push(Container::Item {
                    marker: Some(marker),
                    width,
                });
            }
            Tag::Table(alignments) => {
                self.start_block();
                self.table = Some(Table {
                    alignments,
                    rows: Vec::new(),
                });
            }
            Tag::TableHead | Tag::TableRow => {
                if let Some(table) = &mut self.table {
                    table.rows.push(Vec::new());
                }
            }
            Tag::Emphasis => self.styles.push(Style {
                italic: true,
                ..Style::default()
            }),
            Tag::Strong => self.styles.push(BOLD),
            Tag::Strikethrough => self.styles.push(Style {
                strikethrough: true,
                ..Style::default()
            }),
            Tag::Image { dest_url, .. } => self.image_url = Some(dest_url.to_string()),
            _ => {}
        }
    }

    fn end(&mut self, tag: TagEnd) {
        match tag {
            TagEnd::Paragraph | TagEnd::HtmlBlock => self.flush(),
            TagEnd::Heading(_) | TagEnd::CodeBlock => {
                self.flush();
                self.styles.pop();
            }
            TagEnd::BlockQuote(_) => {
                self.flush();
                self.containers.pop();
                self.styles.pop();
            }
            TagEnd::List(_) => {
                self.flush();
                self.lists.pop();
            }
            TagEnd::Item => {
                // An empty item still shows its bullet.
                if matches!(
                    self.containers.last(),
                    Some(Container::Item {
                        marker: Some(_),
                        ..
                    })
                ) {
                    self.end_line();
                } else {
                    self.flush();
                }
                self.containers.pop();
            }
            TagEnd::TableCell => {
                let cell = std::mem::take(&mut self.text);
                if let Some(row) = self.table.as_mut().and_then(|table| table.rows.last_mut()) {
                    row.push(cell);
                }
            }
            TagEnd::Table => {
                if let Some(table) = self.table.take() {
                    self.push_table(table);
                }
            }
            TagEnd::Emphasis | TagEnd::Strong | TagEnd::Strikethrough => {
                self.styles.pop();
            }
            TagEnd::Image => {
                if let Some(url) = self.image_url.take() {
                    self.push_text(&format!(" ({url})"));
                }
            }
            _ => {}
        }
    }

    fn style(&self) -> Style {
        self.styles
            .iter()
            .fold(Style::default(), |style, inner| Style {
                bold: style.bold || inner.bold,
                dim: style.dim || inner.dim,
                italic: style.italic || inner.italic,
                underline: style.underline || inner.underline,
                strikethrough: style.strikethrough || inner.strikethrough,
                color: inner.color.or(style.color),
                background: None,
            })
    }

    fn push_text(&mut self, text: &str) {
        let style = self.style();
        for (ix, part) in text.split('\n').enumerate() {
            if ix > 0 {
                self.end_line();
            }
            self.text.extend(styled(part, style));
        }
    }

    /// Blocks are a blank line apart, except inside list items.
    fn start_block(&mut self) {
        self.flush();
        let in_item = self
            .containers
            .iter()
            .any(|container| matches!(container, Container::Item { .. }));
        let after_blank = self.lines.last().is_none_or(|line| line.text.is_empty());
        if !in_item && !after_blank {
            self.end_line();
        }
    }

    fn flush(&mut self) {
        if !self.text.is_empty() {
            self.end_line();
        }
    }

    fn end_line(&mut self) {
        let (first, rest) = self.prefixes();
        let text = std::mem::take(&mut self.text);
        self.lines.push(Line { first, rest, text });
    }

    /// What goes before the next line and the rows it wraps onto: quote bars,
    /// and the indent of list items, with the bullet of an item whose first
    /// line this is.
    fn prefixes(&mut self) -> (Text, Text) {
        let plain = Style::default();
        let mut first = Text::new();
        let mut rest = Text::new();
        for container in &mut self.containers {
            match container {
                Container::Quote => {
                    first.extend(styled("▎ ", DIM));
                    rest.extend(styled("▎ ", DIM));
                }
                Container::Item { marker, width } => {
                    let marker = marker.take().unwrap_or_default();
                    first.extend(styled(&format!("{marker:<width$}", width = *width), plain));
                    rest.extend(styled(&" ".repeat(*width), plain));
                }
            }
        }
        (first, rest)
    }

    /// Draws `table` with box lines, its header centered, wrapping cells so
    /// that it fits.
    fn push_table(&mut self, table: Table) {
        let plain = Style::default();
        let (first, rest) = self.prefixes();
        let column_count = table.rows.iter().map(Vec::len).max().unwrap_or(0);
        if column_count == 0 {
            return;
        }
        let mut widths: Vec<usize> = (0..column_count)
            .map(|column| {
                table
                    .rows
                    .iter()
                    .filter_map(|row| row.get(column))
                    .map(|cell| width(cell))
                    .max()
                    .unwrap_or(0)
                    .max(3)
            })
            .collect();
        // Each cell has a border and a space on each side.
        let room = self
            .width
            .saturating_sub(width(&rest) + 3 * column_count + 1);
        while widths.iter().sum::<usize>() > room {
            match widths.iter_mut().max() {
                Some(widest) if *widest > 3 => *widest -= 1,
                _ => break,
            }
        }
        let border = |left: &str, middle: &str, right: &str| {
            let mut text = styled(left, plain);
            for (ix, width) in widths.iter().enumerate() {
                if ix > 0 {
                    text.extend(styled(middle, plain));
                }
                text.extend(styled(&"─".repeat(width + 2), plain));
            }
            text.extend(styled(right, plain));
            text
        };
        let mut rows = vec![border("┌", "┬", "┐")];
        for (row_ix, row) in table.rows.iter().enumerate() {
            if row_ix == 1 {
                rows.push(border("├", "┼", "┤"));
            }
            let cells: Vec<Vec<Text>> = widths
                .iter()
                .enumerate()
                .map(|(column, width)| {
                    wrap(
                        &Line::new(row.get(column).cloned().unwrap_or_default()),
                        *width,
                    )
                })
                .collect();
            let height = cells.iter().map(Vec::len).max().unwrap_or(1);
            for line_ix in 0..height {
                let mut text = styled("│", plain);
                for (column, cell) in cells.iter().enumerate() {
                    let content = cell.get(line_ix).cloned().unwrap_or_default();
                    let free = widths[column].saturating_sub(width(&content));
                    let alignment = if row_ix == 0 {
                        Alignment::Center
                    } else {
                        table
                            .alignments
                            .get(column)
                            .copied()
                            .unwrap_or(Alignment::None)
                    };
                    let left = match alignment {
                        Alignment::Center => free / 2,
                        Alignment::Right => free,
                        Alignment::Left | Alignment::None => 0,
                    };
                    text.extend(styled(&" ".repeat(left + 1), plain));
                    text.extend(content);
                    text.extend(styled(&" ".repeat(free - left + 1), plain));
                    text.extend(styled("│", plain));
                }
                rows.push(text);
            }
        }
        rows.push(border("└", "┴", "┘"));
        for (ix, row) in rows.into_iter().enumerate() {
            self.lines.push(Line {
                first: if ix == 0 { first.clone() } else { rest.clone() },
                rest: rest.clone(),
                text: row,
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use claude_sessions::ToolResult;

    #[test]
    fn the_input_rows_are_counted_as_the_script_folds_its_hint() {
        // What the script's own `fold -s` makes of the hint at these widths
        // (zsh with a UTF-8 locale, 2026-10-18), with its rule, input row
        // and the rule under it.
        let script = [
            (9, 15),
            (14, 10),
            (20, 8),
            (25, 7),
            (30, 6),
            (34, 6),
            (40, 5),
            (52, 5),
            (66, 5),
            (67, 4),
            (80, 4),
        ];
        for (columns, rows) in script {
            assert_eq!(input_rows(columns), rows, "{columns} columns");
        }
        assert!(PREVIEW_SCRIPT.contains(&format!("hint='{HINT}'")));
    }

    #[test]
    fn the_script_titles_its_tab_before_each_handoff() {
        let line_before = |handoff: &str| {
            let lines: Vec<&str> = PREVIEW_SCRIPT.lines().map(str::trim).collect();
            let index = lines
                .iter()
                .position(|line| line.starts_with(handoff))
                .unwrap_or_else(|| panic!("{handoff} is in the script"));
            index
                .checked_sub(1)
                .and_then(|index| lines.get(index))
                .copied()
                .unwrap_or_default()
        };
        // The box counts the message as sent from before `claude --bg`
        // starts the session with it, which takes a few seconds.
        assert_eq!(
            line_before("output=$(claude --bg"),
            r"print -n '\e]0;claude preview: sent\a'"
        );
        // The path that opens an old background session titles the tab
        // for the box to send the message again, as `claude attach` takes
        // none.
        assert_eq!(
            line_before("exec claude attach $job"),
            r"print -n '\e]0;claude preview: attach\a'"
        );
    }

    /// Rows of `line` in a terminal `columns` wide, which moves a wide
    /// character that doesn't fit at the end of a row to the next one.
    fn terminal_rows(line: &str, columns: usize) -> usize {
        let mut rows = 1;
        let mut column = 0;
        for char in line.chars() {
            let width = char.width().unwrap_or(0);
            if column + width > columns {
                rows += 1;
                column = 0;
            }
            column += width;
        }
        rows
    }

    #[test]
    #[allow(
        clippy::disallowed_methods,
        reason = "the test runs the script's own zsh function"
    )]
    fn the_conversation_rows_are_counted_as_the_terminal_wraps_them() {
        let start = PREVIEW_SCRIPT
            .find("conversation_rows() {")
            .expect("the script counts the conversation's rows");
        let end = start
            + PREVIEW_SCRIPT[start..]
                .find("\n}\n")
                .expect("the function ends")
            + 3;
        let function = &PREVIEW_SCRIPT[start..end];
        let lines = [
            format!("  {}", "汉".repeat(42)),
            format!("  a{}b", "字".repeat(30)),
            "plain text that is long enough to wrap in a narrow tab".to_string(),
            String::new(),
        ];
        let transcript = std::env::temp_dir().join(format!(
            "zed-preview-rows-test-{}.txt",
            std::process::id()
        ));
        std::fs::write(&transcript, lines.join("\n") + "\n").expect("writes the transcript");
        // Also without a locale, as in the terminal of an app started from
        // the Dock.
        for (columns, locale) in [9, 20, 29, 30, 44, 80]
            .into_iter()
            .flat_map(|columns| [(columns, Some("en_US.UTF-8")), (columns, None)])
        {
            let mut command = std::process::Command::new("zsh");
            command.args([
                "-f",
                "-c",
                &format!(
                    "COLUMNS={columns}; transcript='{}'\n{function}conversation_rows",
                    transcript.display()
                ),
            ]);
            match locale {
                Some(locale) => command.env("LC_ALL", locale),
                None => command.env_remove("LC_ALL").env_remove("LC_CTYPE").env_remove("LANG"),
            };
            let output = command.output();
            // No zsh on this machine.
            let Ok(output) = output else {
                break;
            };
            let counted: usize = String::from_utf8_lossy(&output.stdout)
                .trim()
                .parse()
                .expect("the function prints a number");
            let expected: usize = lines.iter().map(|line| terminal_rows(line, columns)).sum();
            assert_eq!(counted, expected, "{columns} columns, locale {locale:?}");
        }
        std::fs::remove_file(&transcript).ok();
    }

    fn plain_rows(lines: &[Line], columns: usize) -> Vec<String> {
        lines
            .iter()
            .flat_map(|line| wrap(line, columns))
            .map(|row| row.iter().map(|(c, _)| c).collect::<String>())
            .collect()
    }

    fn without_escapes(text: &str) -> String {
        let mut plain = String::new();
        let mut chars = text.chars();
        while let Some(c) = chars.next() {
            if c == '\x1b' {
                chars.by_ref().find(|c| *c == 'm');
            } else {
                plain.push(c);
            }
        }
        plain
    }

    #[test]
    fn wraps_between_words_and_next_to_wide_characters() {
        let line = Line {
            first: styled("⏺ ", PLAIN),
            rest: styled("  ", PLAIN),
            text: styled("one two three 中文的句子", PLAIN),
        };
        assert_eq!(
            plain_rows(&[line], 11),
            ["⏺ one two", "  three 中", "  文的句子"]
        );
    }

    #[test]
    fn lays_out_markdown() {
        let source = "# Title\n\nSome **bold** and `code`.\n\n1. first\n   - nested\n2. second\n\n> quoted\n\n| a | bb |\n|---|---:|\n| 1 | 2 |";
        let lines = Markdown::new(LIGHT, 40).render(source);
        assert_eq!(
            plain_rows(&lines, 40),
            [
                "Title",
                "",
                "Some bold and code.",
                "",
                "1. first",
                "   - nested",
                "2. second",
                "",
                "▎ quoted",
                "",
                "┌─────┬─────┐",
                "│  a  │ bb  │",
                "├─────┼─────┤",
                "│ 1   │   2 │",
                "└─────┴─────┘",
            ]
        );
        let bold = lines[2]
            .text
            .iter()
            .find(|(c, _)| *c == 'b')
            .map(|(_, style)| *style);
        assert_eq!(bold, Some(BOLD));
        let code = lines[2]
            .text
            .iter()
            .find(|(c, _)| *c == 'c')
            .map(|(_, style)| *style);
        assert_eq!(code.and_then(|style| style.color), Some(LIGHT.blue));
    }

    #[test]
    fn shrinks_a_wide_table_by_wrapping_cells() {
        let source = "| name | what it does |\n|---|---|\n| x | a long description of it |";
        let lines = Markdown::new(LIGHT, 24).render(source);
        assert!(
            plain_rows(&lines, 24)
                .iter()
                .all(|row| row.chars().count() <= 24)
        );
        assert_eq!(plain_rows(&lines, 24)[3], "│ x    │ a long        │");
    }

    #[test]
    fn lays_out_a_conversation() {
        let tool =
            |id: &str, name: &str, input: serde_json::Value, result: Option<(&str, bool)>| {
                TranscriptItem::Tool(ToolCall {
                    id: id.into(),
                    name: name.into(),
                    input,
                    result: result.map(|(text, is_error)| ToolResult {
                        text: text.into(),
                        is_error,
                    }),
                })
            };
        let preview = Preview {
            session_id: "s1".into(),
            title: "Fix build".into(),
            cwd: PathBuf::from("/work"),
            items: vec![
                TranscriptItem::You("fix it\nplease".into()),
                tool(
                    "t1",
                    "Read",
                    serde_json::json!({"file_path": "/work/a.rs"}),
                    Some(("x", false)),
                ),
                tool(
                    "t2",
                    "Grep",
                    serde_json::json!({"pattern": "fn"}),
                    Some(("x", false)),
                ),
                tool(
                    "t3",
                    "Read",
                    serde_json::json!({"file_path": "/work/b.rs"}),
                    Some(("x", false)),
                ),
                tool(
                    "t4",
                    "Bash",
                    serde_json::json!({"command": "cargo build"}),
                    Some(("1\n2\n3\n4\n5", false)),
                ),
                tool(
                    "t5",
                    "Edit",
                    serde_json::json!({
                        "file_path": "/work/src/main.rs",
                        "old_string": "a\nb\nc",
                        "new_string": "a\nB\nB2\nc",
                    }),
                    Some(("ok", false)),
                ),
                tool(
                    "t6",
                    "Bash",
                    serde_json::json!({"command": "false"}),
                    Some(("Exit code 1", true)),
                ),
                tool(
                    "t7",
                    "Bash",
                    serde_json::json!({"command": "sleep 100"}),
                    None,
                ),
                TranscriptItem::Interrupted,
                TranscriptItem::Claude("Done, **fixed**.\x1b[2J".into()),
            ],
            earlier: 3,
            palette: LIGHT,
        };
        let text = preview.text(40);
        let padding = " ".repeat(32);
        assert_eq!(
            without_escapes(&text),
            format!(
                "Fix build\n\
                 \n… 3 earlier messages and tool calls\n\
                 \n❯ fix it{padding}\n  please{padding}\n\
                 \n  Searched for 1 pattern, read 2 files\n\
                 \n⏺ Bash(cargo build)\n  ⎿  1\n     2\n     3\n     … +2 lines\n\
                 \n⏺ Update(src/main.rs)\n  ⎿  Added 2 lines, removed 1 line\n\
                 \n⏺ Bash(false)\n  ⎿  Error: Exit code 1\n\
                 \n⏺ Bash(sleep 100)\n  ⎿  Interrupted · What should Claude\n     do instead?\n\
                 \n⏺ Done, fixed.[2J\n\
                 \n"
            )
        );
        let user_background = format!("48;2;{};{};{}", 240, 240, 240);
        assert!(
            text.lines()
                .nth(4)
                .is_some_and(|row| row.contains(&user_background))
        );
    }

    /// Prints the preview of your most recent session, to look at with
    /// `cargo test -p claude_sidebar -- --ignored --nocapture print_real_preview`.
    #[test]
    #[ignore]
    fn print_real_preview() {
        let projects = util::paths::home_dir().join(".claude/projects");
        let newest = std::fs::read_dir(&projects)
            .unwrap()
            .flatten()
            .flat_map(|project| {
                std::fs::read_dir(project.path())
                    .into_iter()
                    .flatten()
                    .flatten()
            })
            .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "jsonl"))
            .max_by_key(|entry| {
                entry
                    .metadata()
                    .and_then(|metadata| metadata.modified())
                    .ok()
            })
            .unwrap()
            .path();
        let columns = std::env::var("COLUMNS")
            .ok()
            .and_then(|columns| columns.parse().ok());
        let preview = Preview::read(
            "s".into(),
            "Newest session".into(),
            PathBuf::from("/"),
            &newest,
            false,
        )
        .unwrap();
        print!("{}", preview.text(columns.unwrap_or(100)));
    }
}
