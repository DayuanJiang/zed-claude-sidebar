# Starts Claude Code itself for the sidebar, as the program `zed-term`
# keeps (kind `claude-plain`), and ends as that Claude: its pid is the one
# the keeper started. A plain Claude, where Claude Code's own background
# sessions were used until 2026-11-26: Code Mode works in it, it edits a
# repository's files without a worktree first, and nothing ends it after an
# idle hour.
#
#   new <session id>                   a new session with that id
#   fork <new id> <source id>          a copy of session <source id>
#   resume <session id> [--continue] [--saved-env] [--fork-of <source id>]
#
# `--continue` gives Claude a first message that says its work was cut off,
# as after the host went down while it worked. `--saved-env` starts with the
# environment the session had when it first started, as the keeper and the
# boot script start it without a tab's. `--fork-of` names the session a
# copy without a message of its own was made from, to make the copy again.
#
# The keeper gives ZED_TERM_ID, its name, and ZED_TERM_PROGRAM, its file,
# which the hooks run to tell how each turn ended (`zed-term turn`).
mode=$1
shift
state=$HOME/.cache/zed-term/claude/$ZED_TERM_ID

fail() {
  printf "Claude couldn't start:\n%s\n" "$1"
  exit 1
}

id= source= cut_off= saved=
case $mode in
  new)
    id=$1
    ;;
  fork)
    id=$1 source=$2
    ;;
  resume)
    id=$1
    shift
    while [ "$#" -gt 0 ]; do
      case $1 in
        --continue) cut_off=1 ;;
        --saved-env) saved=1 ;;
        --fork-of)
          source=$2
          shift
          ;;
        *) fail "resume doesn't take $1" ;;
      esac
      shift
    done
    ;;
  *) fail "unknown mode $mode" ;;
esac
case $id in '' | *[!0-9a-fA-F-]*) fail "not a session's id: $id" ;; esac
case $source in *[!0-9a-fA-F-]*) fail "not a session's id: $source" ;; esac

# A start by the keeper after a crash, or by the boot script, has none of
# what a tab's environment gives a session, as the variables of its project,
# so it takes the environment of the tab that last started the session, and
# on top of it its own: a credential that changed since is the one of now.
# The tab's PATH stays in front, as it found `claude`, which the PATH of a
# boot script may not.
if [ -n "$saved" ]; then
  if [ -f "$state.env" ]; then
    now=$(export -p)
    now_path=$PATH
    # shellcheck disable=SC1090
    . "$state.env"
    saved_path=$PATH
    eval "$now"
    [ -n "$saved_path" ] && PATH=$saved_path:$now_path
    export PATH
  fi
elif [ -n "$ZED_TERM_ID" ]; then
  (umask 077 && export -p > "$state.env.$$" && mv "$state.env.$$" "$state.env") ||
    rm -f "$state.env.$$"
fi

# After the environment: where Claude keeps its files is part of it.
config=${CLAUDE_CONFIG_DIR:-$HOME/.claude}

# The mode the session ended in. Claude Code writes it into the transcript
# as it ends (after the last message; seen with 2.1.332 on a Stop), which
# also tells a mode chosen with Shift+Tab after the last turn: on
# 2026-11-26 a session stopped in plan mode came back skipping permissions,
# as the hook had noted that mode at the turn before. Where Claude was
# killed, the mode the hook noted when the last turn ended, else the last
# one the transcript names. Claude Code brings a mode back by itself, but
# not the one that skips permissions.
last_mode() {
  turn=$HOME/.cache/zed-claude/turns/$id
  found=
  if [ -n "$transcript" ]; then
    found=$(tail -c 400000 "$transcript" | awk '
      /"type":"permission-mode","permissionMode":"/ {
        mode = $0
        sub(/.*"type":"permission-mode","permissionMode":"/, "", mode)
        sub(/".*/, "", mode)
        at = NR
      }
      /"type":"(user|assistant)"/ { message = NR }
      END { if (at > message) print mode }')
  fi
  [ -n "$found" ] ||
    found=$(sed -n 's/.*"mode": *"\([A-Za-z]*\)".*/\1/p' "$turn" 2>/dev/null | head -n 1)
  if [ -z "$found" ] && [ -n "$transcript" ]; then
    found=$(tail -c 400000 "$transcript" |
      sed -n 's/.*"type":"permission-mode","permissionMode":"\([A-Za-z]*\)".*/\1/p' | tail -n 1)
  fi
  printf '%s' "$found"
}

transcript=
for file in "$config"/projects/*/"$id".jsonl; do
  [ -f "$file" ] && transcript=$file
done

# A folder of the session's own for its temporary files, which a background
# session has as its job's (`$CLAUDE_JOB_DIR/tmp`, named in its system
# prompt): the owner's rules and skills put scripts, test folders and
# worktrees there, `/tmp` is every session's and empty after a restart of
# the machine, and a session that goes on after one needs what it left. A
# session that was a background job keeps that job's folder. Claude itself
# must not have the variable, as it takes it for the sign of a background
# session, so a hook puts it into the file Claude Code reads ahead of each
# shell command.
work=
job=$(grep -l "\"sessionId\": *\"$id\"" "$config"/jobs/*/state.json 2> /dev/null | head -n 1)
[ -n "$job" ] && [ -d "${job%/state.json}/tmp" ] && work=${job%/state.json}
[ -n "$work" ] || work=$HOME/.cache/zed-claude/jobs/$id
mkdir -p "$work/tmp" 2> /dev/null || work=

# A path goes between double quotes of a shell command, which goes into a
# JSON string: each has characters to escape.
quoted() {
  printf '%s' "$1" | sed 's/[\\"$`]/\\&/g'
}
hook() {
  text=$(printf '%s' "$2" | sed 's/[\\"]/\\&/g')
  printf '"%s":[{"hooks":[{"type":"command","command":"%s"}]}]' "$1" "$text"
}
hooks=
if [ -n "$work" ]; then
  # The line it writes has the folder between single quotes.
  line=$(printf '%s' "$work" | sed "s/'/'\\\\''/g")
  hooks=$(hook SessionStart "printf \"export CLAUDE_JOB_DIR='%s'\\\\n\" \"$(quoted "$line")\" >> \"\$CLAUDE_ENV_FILE\"")
fi
# The hooks that tell the sidebar how each turn ended.
if [ -x "$ZED_TERM_PROGRAM" ]; then
  program=$(quoted "$ZED_TERM_PROGRAM")
  for turn in "UserPromptSubmit prompt" "Stop stop" "StopFailure fail"; do
    hooks=${hooks:+$hooks,}$(hook "${turn% *}" "\"$program\" turn ${turn#* }")
  done
fi
[ -n "$hooks" ] && hooks="{\"hooks\":{$hooks}}"

set --
case $mode in
  new)
    set -- --dangerously-skip-permissions --session-id "$id"
    ;;
  fork)
    set -- --dangerously-skip-permissions --resume "$source" --fork-session --session-id "$id"
    ;;
  resume)
    if [ -n "$transcript" ]; then
      case $(last_mode) in
        '' | bypassPermissions) set -- --dangerously-skip-permissions ;;
        *) set -- --allow-dangerously-skip-permissions --permission-mode "$(last_mode)" ;;
      esac
      set -- "$@" --resume "$id"
    elif [ -n "$source" ]; then
      set -- --dangerously-skip-permissions --resume "$source" --fork-session --session-id "$id"
    else
      # A session without a message has no transcript to resume.
      set -- --dangerously-skip-permissions --session-id "$id"
    fi
    ;;
esac
[ -n "$hooks" ] && set -- "$@" --settings "$hooks"
[ -n "$work" ] && set -- "$@" --append-system-prompt "Use \`\$CLAUDE_JOB_DIR/tmp\` (\`$work/tmp\`) for temporary files (scripts, intermediate outputs, test folders, worktrees) instead of \`/tmp\`: other sessions share \`/tmp\`, and a restart of the machine empties it. The folder exists, belongs to this session alone and stays after a restart. What the user should keep belongs somewhere durable."

if [ -n "$cut_off" ]; then
  # Right after a boot the network and the credentials may not be there
  # yet, and the message would end in an error.
  if [ -r /proc/uptime ]; then
    up=$(cut -d. -f1 /proc/uptime)
  else
    # "{ sec = 1764000000, usec = 123456 } ...": the first number.
    booted=$(sysctl -n kern.boottime 2>/dev/null | sed -n 's/^{ sec = \([0-9]*\),.*/\1/p')
    up=$(($(date +%s) - ${booted:-0}))
  fi
  [ "${up:-60}" -lt 60 ] && sleep $((60 - up))
  message=$(cat "$HOME/.config/zed-claude/reboot-prompt" 2>/dev/null)
  [ -n "$message" ] ||
    message='The machine restarted, or this session was cut off, while you were working. Go on with what you were doing.'
  set -- "$@" "$message"
fi

# The sidebar tells by this title that Claude starts, until its input row
# shows.
[ "$mode" = resume ] && printf '\033]0;claude (starting)\007'
exec claude "$@"
