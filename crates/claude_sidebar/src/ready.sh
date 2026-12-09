# Starts a new Claude session in the folder $1 in the background before a
# click asks for one. The sidebar runs this when the pointer comes to rest on
# a project's "+": Claude Code takes about half a second to set a session up,
# and the pointer rests there about that long before the click, so the tab
# the click opens finds the session started. That tab takes it by the name $2
# (`attach.sh new <name>`). A session no tab took within $3 seconds stops and
# goes, and so does one still waiting when another is started: one waits on a
# host at a time.
# With `zed-term` on the host ($4, its file under ~/.cache/zed-term/bin) and
# the size the click's tab will have ($5 columns, $6 lines, $7 by $8 pixels:
# that of the Claude tab in front; 0 when there is none), `claude attach`
# starts under its keeper as well, with $9 lines of scrollback, so that the
# click's tab only has to connect. Without the size the tab starts it, as
# Claude would draw for another size first and again once the tab has its
# own, a quarter of a second later.
# Prints "ready <job>".
#
# Where the sidebar's `zed-term` is (and the launcher's file, which
# ZED_CLAUDE_LAUNCH names), the session is a plain Claude with the id $2
# under a keeper of its own (since 2026-11-26, see `launch.sh`), started
# through `zed-term claude ahead` behind the lock every start of that
# session takes, so a click that comes before it is up starts no second
# one. The click's tab runs `attach.sh new <id>` and connects. The keeper
# ends it when no tab came within the limit. It needs the size: without one
# nothing starts ahead ("ready none"), and the click starts the session.
folder=$1
name=$2
limit=$3
keeper=$4
program=$HOME/.cache/zed-term/bin/$keeper
if [ -n "$keeper" ] && [ -x "$program" ] && [ -n "$ZED_CLAUDE_LAUNCH" ]; then
  case $ZED_CLAUDE_LAUNCH in
    /*) from=$ZED_CLAUDE_LAUNCH ;;
    *) from=$HOME/.cache/zed-sidebar/$ZED_CLAUDE_LAUNCH ;;
  esac
  launcher=$HOME/.cache/zed-claude/bin/launch.sh
  if ! cmp -s "$from" "$launcher"; then
    [ -f "$from" ] && mkdir -p "${launcher%/*}" && cp "$from" "$launcher.$$" &&
      mv "$launcher.$$" "$launcher" || exit 1
  fi
  if [ "${5:-0}" -gt 0 ] && [ "${6:-0}" -gt 0 ]; then
    cd "$folder" || exit 1
    "$program" claude ahead "$name" --launcher "$launcher" --size "$5" "$6" "${7:-0}" "${8:-0}" \
      --expire "$limit" --scrollback "${9:-10000}" --title "claude $name" > /dev/null || exit 1
    echo "ready $name"
  else
    echo "ready none"
  fi
  exit 0
fi
dir=$HOME/.cache/zed-claude/ready
mkdir -p "$dir" && chmod 700 "$dir" || exit 1
ready=$dir/$name

# What goes on after this script ended: ends the sessions that waited before
# this one (their files, from $3 on) and, after the limit $2, this one, under
# the file $1. A tab that took a session renamed its file, so it runs on, and
# so does one somebody wrote to, as on another Mac, whose sidebar lists it: a
# job's id is the start of its session's, which names its transcript.
# A program of its own with a text of its own: `ps` shows the text for the
# whole limit, and a tab's script is told by what its text says.
later='
end() {
  job=$(cat "$1" 2>/dev/null)
  mv "$1" "$1.gone" 2>/dev/null || return 0
  rm -f "$1.gone"
  [ -n "$job" ] || return 0
  grep -q -s "\"type\":\"user\"" "$HOME"/.claude/projects/*/"$job"*.jsonl && return 0
  claude stop "$job" > /dev/null 2>&1
  claude rm "$job" > /dev/null 2>&1
}
ready=$1
limit=$2
shift 2
for file in "$@"; do
  end "$file"
done
sleep "$limit"
end "$ready"'

others=
for file in "$dir"/*; do
  case $file in *.starting | *.new | *.gone | *.used) continue ;; esac
  [ -f "$file" ] && others="$others $file"
done

# A tab whose click came before Claude answered waits while this file is
# there.
: > "$ready.starting"
trap 'rm -f "$ready.starting"' EXIT
cd "$folder" || exit 1
output=$(claude --bg --dangerously-skip-permissions 2>&1 < /dev/null)
short=$(printf '%s\n' "$output" | sed -n 's/.*backgrounded[^0-9a-f]*\([0-9a-f]\{8\}\).*/\1/p' | head -n 1)
if [ -z "$short" ]; then
  # As in a folder Claude Code doesn't trust, where the tab asks.
  printf '%s\n' "$output" >&2
  exit 1
fi
printf '%s\n' "$short" > "$ready.new" && mv "$ready.new" "$ready" || exit 1
rm -f "$ready.starting"
trap - EXIT

program=$HOME/.cache/zed-term/bin/$keeper
if [ -n "$keeper" ] && [ -x "$program" ] && [ "${5:-0}" -gt 0 ] && [ "${6:-0}" -gt 0 ]; then
  mkdir -p "$HOME/.cache/zed-term/log"
  # In a session of its own, as the keeper a tab starts, so that it outlives
  # this command's connection.
  own_session=
  command -v setsid > /dev/null 2>&1 && own_session=setsid
  $own_session "$program" keep "claude-$short" "$folder" "$5" "$6" "$7" "$8" "$9" \
    --kind claude --title "claude $short" -- claude attach "$short" \
    < /dev/null > /dev/null 2>> "$HOME/.cache/zed-term/log/claude-$short.log" &
fi

# shellcheck disable=SC2086
sh -c "$later" zed-claude-ready "$ready" "$limit" $others < /dev/null > /dev/null 2>&1 &
printf 'ready %s\n' "$short"
