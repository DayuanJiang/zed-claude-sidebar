# Shows a Claude session in this terminal. With `open <id>` it starts the
# session first when it doesn't run, with `new <id>` a new session with that
# id (the one `ready.sh` started before the click, when it did), and with
# `fork <id> <new id>` a copy of session <id>.
#
# Where the sidebar's `zed-term` is (it names it in ZED_TERM_KEEPER, with the
# tab's ids in ZED_TERM_INSTALL, ZED_TERM_PROCESS and ZED_TERM_TAB, and the
# launcher's file in ZED_CLAUDE_LAUNCH), a session this script starts is a
# plain `claude` that `zed-term` keeps (since 2026-11-26; see `launch.sh`
# and `zed-term claude`): every tab of it connects to its keeper, one shows
# it at a time, and it goes on while no tab does. Everything below about
# `claude attach` is for the background sessions of Claude Code that the
# sidebar started before, which run on until they end, and for a machine
# without `zed-term`, where a session is started with `claude --bg` as
# before.
#
# A background session is shown through `claude attach`. On an SSH host where the sidebar put its `zed-term` (it names
# it in ZED_TERM_KEEPER, with the tab's ids in ZED_TERM_INSTALL,
# ZED_TERM_PROCESS and ZED_TERM_TAB), `claude attach` runs under `zed-term`,
# which every Zed tab of the job connects to: one shows it at a time, the
# others watch it until Enter, and it goes on while their connection is
# away. Otherwise, with tmux 3.4 or newer, `claude attach` runs in a tmux
# server of the job's own, which every Zed tab of the job attaches to, so
# they all show it live. Without either, one
# Zed tab shows a background session at a time: with `open <id> take` this
# one takes it from the others, which then watch until Enter takes it back;
# without `take` this one watches when another shows it. With `open <id>
# again`, as a tab whose connection dropped starts its `ssh` again, a
# session that Stop ended meanwhile stays stopped, and one that only went
# down with the host, as in its daily reboot, starts again. With `open <id>
# reopen`, as a tab from last time comes back when Zed starts, a session
# that no longer runs stays as it is and the tab closes. With `open <id>
# back`, as a tab this Zed showed comes back in the project taking the
# place of one whose server went away, the session starts again unless Stop
# ended it.
mode=$1
id=$2
take=$3
# The sidebar tells this script by its title while it runs, also while a
# session starts in the background, which can take long after a reboot.
printf '\033]0;claude\007'

# The tab starts in the project's folder. A session kept with a worktree
# Claude made there belongs in that worktree, which the sidebar names in
# ZED_CLAUDE_FOLDER, while it is still there: one removed after a merge
# leaves the session to the project's folder, where Claude finds it by its
# id. Until 2026-11-19 the sidebar asked the host whether the worktree was
# there before it started the tab, a command over the connection for every
# tab of such a session. Claude doesn't get the variable.
[ -d "${ZED_CLAUDE_FOLDER:-}" ] && cd "$ZED_CLAUDE_FOLDER" 2>/dev/null
unset ZED_CLAUDE_FOLDER

# A tab Zed hasn't drawn yet, as one behind others after a restart, has a
# terminal of 0 by 0, the size a terminal has until someone sets one.
# `zed-term` connects such a tab at once and keeps the session's size. What
# runs in this tab without it gives the terminal's size to the session, also
# in every other terminal attached to it, so it waits until Zed draws the
# tab, as when you switch to it, and the size stays for 0.1 seconds, as Zed
# sizes a tab in steps.
wait_for_size() {
  last=
  while size=$(stty size 2>/dev/null); do
    [ "$size" != "0 0" ] && [ "$size" = "$last" ] && return
    last=$size
    sleep 0.1
  done
}

# The tab stays when this script ends with an error, and shows why; the
# script is done, so nothing waits for the new session any more, and a
# message the tab's box holds doesn't go to the script.
fail() {
  printf "Claude couldn't start in the background:\n%s\n" "$1"
  exit 1
}

# Whether the sidebar's `zed-term` and the launcher are here, for a plain
# Claude: sets `keeper` and `launcher`. The launcher goes to a place of its
# own that nothing cleans up, as a session that runs for weeks is started
# again from it after a crash or a boot; a newer one takes its place.
plain_keeper() {
  [ -n "$ZED_TERM_KEEPER" ] && [ -n "$ZED_CLAUDE_LAUNCH" ] || return 1
  keeper=$HOME/.cache/zed-term/bin/$ZED_TERM_KEEPER
  [ -x "$keeper" ] || return 1
  case $ZED_CLAUDE_LAUNCH in
    /*) from=$ZED_CLAUDE_LAUNCH ;;
    *) from=$HOME/.cache/zed-sidebar/$ZED_CLAUDE_LAUNCH ;;
  esac
  launcher=$HOME/.cache/zed-claude/bin/launch.sh
  cmp -s "$from" "$launcher" && return 0
  [ -f "$from" ] || return 1
  mkdir -p "${launcher%/*}" && cp "$from" "$launcher.$$" && mv "$launcher.$$" "$launcher"
}

# Shows the plain Claude of a session in this tab through `zed-term claude
# <mode> <session id> <more>`, which finds the keeper that runs the
# session, or starts one, with every start of a session behind one lock.
plain() {
  exec "$keeper" claude "$@" --install "$ZED_TERM_INSTALL" --process "$ZED_TERM_PROCESS" \
    --tab "$ZED_TERM_TAB" --launcher "$launcher" --scrollback "${ZED_TERM_SCROLLBACK:-10000}"
}

# Whether a `zed-term` keeps the Claude with pid $1: a state file names it,
# and the keeper that file names is above it, as its parent or further up
# (Claude starts itself again as a child of its process when you turn on
# Code Mode in its first dialog). A state file stays when the host goes
# down, and another process can have its pid after the boot.
kept_by_keeper() {
  for file in "$HOME"/.cache/zed-term/claude/*; do
    case ${file##*/} in *.*) continue ;; esac
    [ -f "$file" ] || continue
    [ "$(sed -n 's/^pid=//p' "$file")" = "$1" ] || continue
    keeper_pid=$(sed -n 's/^keeper=//p' "$file")
    above=$1
    for level in 1 2 3 4; do
      above=$(ps -o ppid= -p "$above" 2>/dev/null | tr -d ' ')
      [ -n "$above" ] || break
      [ "$above" = "$keeper_pid" ] && return 0
    done
  done
  return 1
}

# Whether a background job of Claude Code holds the session, from before
# the sidebar started plain sessions: sets `job`. Its files tell first, as
# asking Claude Code takes a start of it.
legacy_job() {
  [ -f "$HOME/.claude/jobs/$short/state.json" ] ||
    grep -q -s '"resumeSessionId": *"'"$id"'"' "$HOME"/.claude/jobs/*/state.json || return 1
  agents_list=$(agents)
  stopped
}

# One script at a time decides what becomes of a background job that
# doesn't run: a tab that comes back by itself wakes it, a click moves its
# session on to a plain Claude, and both at once, as from two Macs after
# the host came back, would leave two Claudes with one conversation. The
# lock is a folder; one a script left that was ended goes after a minute.
legacy_lock() {
  lock=$HOME/.cache/zed-claude/legacy/$1
  mkdir -p "${lock%/*}"
  tries=0
  until mkdir "$lock" 2> /dev/null; do
    [ -n "$(find "$lock" -maxdepth 0 -mmin +1 2> /dev/null)" ] && rmdir "$lock" 2> /dev/null
    tries=$((tries + 1))
    [ "$tries" -lt 80 ] || return 1
    sleep 0.1
  done
}

legacy_unlock() {
  rmdir "$HOME/.cache/zed-claude/legacy/$1" 2> /dev/null
}

# Starts Claude in the background and sets `short` to the id `claude attach`
# takes. Claude Code gives a background session that id when it starts, from
# the start of its session id, and keeps it when `/clear` moves on to a new
# session id, so it isn't always the start of the current one.
start_background() {
  output=$(claude --bg --dangerously-skip-permissions "$@" 2>&1)
  case $output in
    *'not trusted'*)
      # Claude Code runs nothing in the background in a folder it doesn't
      # trust, and trusts the home folder one session at a time. In this
      # terminal it can ask, and the session works as it did before.
      printf '\033]0;claude\007'
      wait_for_size
      exec claude --dangerously-skip-permissions "$@"
      ;;
  esac
  short=$(printf '%s\n' "$output" | sed -n 's/.*backgrounded[^0-9a-f]*\([0-9a-f]\{8\}\).*/\1/p' | head -n 1)
  [ -n "$short" ] || fail "$output"
}

# The `claude attach <job>` processes of other Zed tabs, told by their
# parent, this script, which runs in them as the file
# `.cache/zed-sidebar/attach-claude-<hash>` on an SSH host (as `sh -c
# <script>` from a Zed before 2026-11-25) and as the file
# `zed-claude-preview/attach.sh` here. A `claude attach` you started
# yourself is left alone.
zed_clients() {
  ps -ww -eo pid=,ppid=,args= 2>/dev/null | while read -r client parent args; do
    case $args in
      *claude*" attach $1") ;;
      *) continue ;;
    esac
    case $(ps -ww -o args= -p "$parent" 2>/dev/null) in
      */.cache/zed-sidebar/attach-claude-* | *'Shows a Claude session in this terminal'* | *zed-claude-preview/attach.sh*)
        echo "$client"
        ;;
    esac
  done
}

# Waits for Enter while another tab shows the session. Claude leaves the
# terminal in its modes when it is ended: synchronized output, the mouse
# reports, focus events, bracketed paste, the hidden cursor and its own
# screen, and raw input, in which Enter sends a carriage return that never
# ends the line `read` waits for.
watch() {
  printf '\033[?2026l\033[?1006l\033[?1003l\033[?1002l\033[?1000l\033[?1004l\033[?2031l\033[?2004l\033[?25h\033[?1049l'
  printf '\033]0;claude (watching)\007\033[H\033[2J'
  printf 'Shown in another tab or on another Mac. Press Enter to show it here.\n'
  stty sane 2>/dev/null
  read -r _ || exit 0
}

# Whether `zed-term` keeps this tab's session, and sets `keeper` to the
# program: on an SSH host (here the script runs as the file
# `zed-claude-preview/attach.sh`), where the sidebar named one, unless the
# job's tmux server from an earlier Zed runs it still, which the tab then
# joins as before.
keeper_keeps() {
  [ -n "$ZED_TERM_KEEPER" ] || return 1
  socket=$HOME/.cache/zed-claude/tmux/$short
  if [ -S "$socket" ] && tmux -S "$socket" has-session 2>/dev/null; then
    return 1
  fi
  keeper=$(sed -n 6p "$HOME/.cache/zed-term/kept/claude-$short" 2>/dev/null)
  [ -x "$keeper" ] || keeper=$HOME/.cache/zed-term/bin/$ZED_TERM_KEEPER
  [ -x "$keeper" ]
}

# Whether this tab's session goes through a tmux server of its job: on an
# SSH host, where the script runs from its file in `~/.cache/zed-sidebar`
# (in a tab on this Mac it runs as the file `zed-claude-preview/attach.sh`,
# and Zed's own quit ends it),
# with tmux 3.4 or newer, which passes links on (OSC 8). `tmux -V` says
# "tmux 3.4", "tmux 3.5a" or "tmux next-3.6".
tmux_keeps() {
  case $0 in */attach.sh) return 1 ;; esac
  version=$(tmux -V 2>/dev/null) || return 1
  version=${version#tmux }
  version=${version#next-}
  major=${version%%.*}
  minor=$(printf '%s' "${version#*.}" | sed 's/[^0-9].*//')
  case $major$minor in '' | *[!0-9]*) return 1 ;; esac
  [ "$major" -gt 3 ] || { [ "$major" -eq 3 ] && [ "$minor" -ge 4 ]; }
}

# Runs `claude attach $1` in the job's tmux server, started with this
# terminal's size when no tab of the job runs it yet, and gives the server
# the title $2 for the tab. The pane's program, the keeper, writes the code
# `claude attach` ends with, as tmux itself ends with 0 also when it failed.
# While a tab of the session exists, also on a Mac that sleeps overnight,
# `claude attach` stays, so Claude Code doesn't retire the session and the
# tab shows it again at once; only once no client was attached for 7 days
# in a row (`ZED_CLAUDE_KEEP_UNWATCHED` seconds) the keeper ends it, as a
# Mac that never comes back would keep the session forever.
# Nothing of tmux shows: no keys of its own, no status line, the program's
# title and mouse modes passed on.
keep() {
  dir=$HOME/.cache/zed-claude/tmux
  mkdir -p "$dir" && chmod 700 "$dir" || return 1
  socket=$dir/$1
  status=$dir/$1.status
  conf=$dir/tmux.conf
  {
    printf '%s\n' 'set -gq prefix None' 'set -gq prefix2 None' \
      'unbind -aq -T prefix' 'unbind -aq -T root' 'unbind -aq -T copy-mode' \
      'unbind -aq -T copy-mode-vi' 'set -gq status off' 'set -gq mouse off' \
      'set -gq focus-events on' 'set -gq window-size latest' 'set -gq escape-time 0' \
      'set -gq set-titles on' "set -gq set-titles-string '#{pane_title}'" \
      'set -gq allow-passthrough on' 'set -gq set-clipboard on' 'set -gq extended-keys on' \
      'set -gq history-limit 2000' 'set -gq remain-on-exit off' \
      "set -gqa terminal-features ',xterm*:RGB:hyperlinks:sync:extkeys'"
    infocmp tmux-256color > /dev/null 2>&1 || printf '%s\n' 'set -gq default-terminal screen-256color'
  } > "$conf.$$" && mv "$conf.$$" "$conf" || return 1
  # shellcheck disable=SC2016
  keeper='job=$1 title=$2 socket=$3 status=$4
printf "\033]2;%s\007" "$title"
rm -f "$status"
(
  limit=${ZED_CLAUDE_KEEP_UNWATCHED:-604800}
  step=60
  [ "$limit" -ge "$step" ] || step=$limit
  [ "$step" -gt 0 ] || step=1
  unwatched=0
  while sleep "$step"; do
    tmux -S "$socket" has-session 2> /dev/null || exit 0
    if [ "$(tmux -S "$socket" list-clients 2> /dev/null | wc -l)" -gt 0 ]; then
      unwatched=0
    else
      unwatched=$((unwatched + step))
    fi
    [ "$unwatched" -lt "$limit" ] || exec tmux -S "$socket" kill-server
  done
) < /dev/null > /dev/null 2>&1 &
watcher=$!
unset TMUX TMUX_PANE
claude attach "$job"
code=$?
kill "$watcher" 2> /dev/null
printf "%s\n" "$code" > "$status"
exit "$code"'
  # Codes of sessions long gone; a server leaves its socket behind.
  find "$dir" -name '*.status' -mtime +30 -exec rm -f {} + 2> /dev/null
  tmux -S "$socket" -f "$conf" new-session -A -s main sh -c "$keeper" keeper "$1" "$2" "$socket" "$status"
  if [ -f "$status" ]; then
    tmux -S "$socket" has-session 2> /dev/null || rm -f "$socket"
    exit "$(cat "$status")"
  fi
  # The server went away while the session may run on, as when tmux was
  # killed: Zed starts the tab's `ssh` again on this code, the one of a
  # dropped connection, once the host still runs the session.
  tmux -S "$socket" has-session 2> /dev/null && exit 0
  exit 255
}

# What `claude agents --json --all` prints, one session per line: what
# `agents_list` holds once it was asked, as each ask starts Claude (0.15 s
# on the devbox).
agents() {
  if [ -n "${agents_list+set}" ]; then
    printf '%s\n' "$agents_list"
  else
    claude agents --json --all 2>/dev/null | tr -d ' \n' | sed 's/},{/}\
{/g'
  fi
}

# Whether `file` is among the files `named` lists, one on each line.
listed() {
  case "
$named
" in
    *"
$1
"*) return 0 ;;
  esac
  return 1
}

# Sets `state` to "background" or "other" when a Claude runs the session,
# `job` to the background session's id for `claude attach`, and `pane` to the
# tmux pane another terminal runs it in, when it runs in tmux.
running() {
  state= job= pane=
  # One search finds the files that name the session; reading every file
  # for it took three programs a file.
  named=$(grep -l -s -F "\"sessionId\":\"$id\"" "$HOME"/.claude/sessions/*.json)
  for file in "$HOME"/.claude/sessions/*.json; do
    [ -f "$file" ] || continue
    listed "$file" || continue
    # The conversation the job shows now comes first. One that ran `/clear`
    # lists those it showed before after it, as former names, whose text
    # can have any character.
    entry=$(cat "$file")
    current=$(printf '%s' "$entry" | grep -o '"sessionId":"[^"]*"' | head -n 1)
    [ "$current" = "\"sessionId\":\"$id\"" ] || continue
    pid=$(printf '%s' "$entry" | sed -n 's/.*"pid":\([0-9]*\).*/\1/p')
    [ -n "$pid" ] && kill -0 "$pid" 2>/dev/null || continue
    # After a crash the pid can belong to another program by now, which
    # started at another time: on Linux its start in clock ticks differs, on
    # macOS it started after the session did.
    start=$(printf '%s' "$entry" | sed -n 's/.*"procStart":"\([0-9]*\)".*/\1/p')
    started=$(printf '%s' "$entry" | sed -n 's/.*"startedAt":\([0-9]*\).*/\1/p')
    if [ -r "/proc/$pid/stat" ]; then
      if [ -n "$start" ] &&
        [ "$(sed 's/.*) //' "/proc/$pid/stat" | cut -d' ' -f20)" != "$start" ]; then
        continue
      fi
    elif [ -n "$started" ] &&
      process_start=$(TZ=UTC LC_ALL=C ps -o lstart= -p "$pid" 2>/dev/null) &&
      process_start=$(TZ=UTC LC_ALL=C date -j -f '%a %b %d %T %Y' \
        "$(printf '%s' "$process_start" | tr -s ' ' | sed 's/^ //; s/ $//')" +%s 2>/dev/null) &&
      [ "$process_start" -gt $((started / 1000 + 5)) ]; then
      continue
    fi
    case $entry in
      *'"kind":"bg"'*)
        state=background
        job=$(printf '%s' "$entry" | sed -n 's/.*"jobId":"\([^"]*\)".*/\1/p')
        ;;
      *)
        state=other
        pane=$(printf '%s' "$entry" | sed -n 's/.*"tmux":"\([^"]*\)".*/\1/p')
        ;;
    esac
    return
  done
}

# Sets `job` to the id Claude Code knows the session by as a background one
# that was stopped, when it does. `claude attach` starts such a session
# again, while resuming it would start a copy under a new id. A job that ran
# `/clear` is listed under the conversation it started with, so its state
# file, which names the conversation it shows now, decides first.
stopped() {
  job=
  # One search of the jobs' files, where there was one for each job (167 on
  # the devbox).
  named=$(grep -l -s '"resumeSessionId": *"'"$id"'"' "$HOME"/.claude/jobs/*/state.json)
  for file in "$HOME"/.claude/jobs/*/state.json; do
    [ -f "$file" ] || continue
    listed "$file" || continue
    candidate=$(basename "$(dirname "$file")")
    if agents | grep "\"id\":\"$candidate\"" | grep -q '"kind":"background"'; then
      job=$candidate
      return 0
    fi
  done
  for candidate in $(agents | grep "\"sessionId\":\"$id\"" | grep '"kind":"background"' |
    sed -n 's/.*[{,]"id":"\([^"]*\)".*/\1/p'); do
    file="$HOME/.claude/jobs/$candidate/state.json"
    if [ -f "$file" ] && ! grep -q '"resumeSessionId": *"'"$id"'"' "$file"; then
      continue
    fi
    job=$candidate
    return 0
  done
  return 1
}

# Sets `short` to the job of the session that `ready.sh` started under the
# name $1 before the click, and takes it, so that its limit doesn't end it.
# A click that came while Claude Code was still starting it waits for it.
# Fails when there is none, as after its limit.
take_ready() {
  ready=$HOME/.cache/zed-claude/ready/$1
  tries=0
  while [ ! -f "$ready" ] && [ -f "$ready.starting" ] && [ "$tries" -lt 100 ]; do
    sleep 0.05
    tries=$((tries + 1))
  done
  mv "$ready" "$ready.used" 2>/dev/null || return 1
  short=$(cat "$ready.used")
  rm -f "$ready.used"
  [ -n "$short" ]
}

# Tells the sidebar by the tab's title that this script starts a session
# that didn't run, which takes as long as Claude Code takes to start: the
# tab's box says so from this title on, until Claude's input row shows.
# Only the script knows it: the sidebar's list of what runs can be older
# than the click, or not read yet.
starts_claude() {
  printf '\033]0;claude (starting)\007'
}

# A new or forked session's tab tells the sidebar its job by its title, as
# the sidebar can't tell which new session in the folder is this one's.
title=claude
case $mode in
  new)
    # The tab's title names the session to the sidebar, as the job's does.
    if [ -n "$id" ] && plain_keeper; then
      plain new "$id" --title "claude $id"
    fi
    { [ -n "$id" ] && take_ready "$id"; } || start_background
    title="claude $short"
    ;;
  fork)
    # The third argument is the copy's id.
    if [ -n "$take" ] && plain_keeper; then
      plain fork "$take" --from "$id" --title "claude $take"
    fi
    start_background --resume "$id" --fork-session
    title="claude $short"
    ;;
  *)
    short=$(printf '%.8s' "$id")
    running
    # What `zed-term claude` is told for this tab: a click takes the
    # session from the tabs that show it.
    case $take in
      take) plain_mode=open plain_take=--take ;;
      again | back | reopen) plain_mode=$take plain_take= ;;
      *) plain_mode=open plain_take= ;;
    esac
    # A background job of Claude Code holds the session, from before the
    # sidebar started plain ones, and doesn't run.
    old_job=
    if [ -z "$state" ] && plain_keeper && legacy_job; then
      old_job=$job
      marker=$HOME/.cache/zed-claude/stopped/$old_job
      legacy_lock "$old_job"
      # What another tab's script did meanwhile.
      running
      if [ -z "$state" ]; then
        if [ "$take" = take ]; then
          # A click moves the session on to a plain Claude. The file keeps
          # every Zed's tabs, and the boot script, from waking the job by
          # themselves beside it; the job's folder stays as it is, with
          # what the session left in it.
          mkdir -p "${marker%/*}" && : > "$marker"
          legacy_unlock "$old_job"
          plain open "$id" --take
        fi
        # A tab that comes back by itself follows the rules below for a
        # job, until a click moved the session on: then `zed-term` has told
        # of it, and brings it back when it went down with the host.
        if [ -f "$marker" ] &&
          grep -q -s -x "session=$id" "$HOME"/.cache/zed-term/claude/*; then
          legacy_unlock "$old_job"
          # shellcheck disable=SC2086
          plain "$plain_mode" "$id" $plain_take
        fi
        # The rules below may wake the job: the lock stays until its
        # Claude shows as running.
        (sleep 5 && legacy_unlock "$old_job") > /dev/null 2>&1 < /dev/null &
      else
        legacy_unlock "$old_job"
      fi
    fi
    case $state in
      other)
        if kept_by_keeper "$pid" && plain_keeper; then
          # shellcheck disable=SC2086
          plain "$plain_mode" "$id" $plain_take
        fi
        if [ -n "$pane" ] && tmux has-session -t "=${pane%%:*}" 2>/dev/null; then
          # A session of its own in the same tmux group shows the window
          # without moving the other terminals of that tmux session, and
          # goes away when this tab closes.
          window=${pane#*:}
          printf '\033]0;claude\007'
          wait_for_size
          exec tmux new-session -t "=${pane%%:*}" \; set-option destroy-unattached on \; \
            select-window -t "${window%%.*}" \; select-pane -t "${window#*.}"
        fi
        printf 'This session is running in another terminal. Quit Claude there, then open it again from the sidebar.\nPress Enter to close.'
        read -r _
        exit 0
        ;;
      background)
        if [ -n "$job" ]; then
          short=$job
          # It runs again, as started by hand: what Stop left is void.
          rm -f "$HOME/.cache/zed-claude/stopped/$job"
        fi
        ;;
      '')
        # A session no background job holds is a plain Claude from here on.
        if [ -z "$old_job" ] && plain_keeper; then
          # shellcheck disable=SC2086
          plain "$plain_mode" "$id" $plain_take
        fi
        # A tab from last time starts nothing: on 2026-11-16 the tab of a
        # session left 16 days before came back with its project, on a click
        # on the project's "+", and started the session again.
        [ "$take" = reopen ] && exit 0
        # Asked once for the checks that follow.
        agents_list=$(agents)
        if stopped; then
          # The sidebar's Stop leaves a file for the job, on any Mac, and
          # Claude Code says "stopped" after a `claude stop` that ended a
          # turn (one whose turn was done stays "done", as after a crash, a
          # reboot or being let go, so the state alone doesn't tell). A tab
          # that comes back in the project taking its project's place, of a
          # session that Stop ended meanwhile, closes, and one whose
          # connection dropped says so; the session stays stopped.
          marker=$HOME/.cache/zed-claude/stopped/$job
          if [ -f "$marker" ] || agents | grep "\"id\":\"$job\"" | grep -q '"state":"stopped"'; then
            [ "$take" = back ] && exit 0
            if [ "$take" = again ]; then
              printf 'This session stopped while the connection was away. Open it again from the sidebar.\n'
              exit 1
            fi
          fi
          # A click on its row starts it again.
          rm -f "$marker"
          short=$job
          starts_claude
        elif [ "$take" = again ]; then
          printf 'This session stopped while the connection was away. Open it again from the sidebar.\n'
          exit 1
        elif agents | grep -q "\"id\":\"$short\""; then
          # Another job already has the id Claude Code would give this
          # conversation (it ran `/clear`), and resuming in the background
          # would start a copy under a new id. In this terminal it resumes
          # under its own id.
          starts_claude
          wait_for_size
          exec claude --dangerously-skip-permissions --resume "$id"
        else
          starts_claude
          start_background --resume "$id"
        fi
        ;;
    esac
    ;;
esac
# `zed-term` keeps the job's `claude attach`, through the program that keeps
# it already when one does, which speaks its version.
if keeper_keeps; then
  set -- attach "claude-$short" --install "$ZED_TERM_INSTALL" --process "$ZED_TERM_PROCESS" \
    --tab "$ZED_TERM_TAB" --new --kind claude --title "$title" --pass-exit \
    --scrollback "${ZED_TERM_SCROLLBACK:-10000}"
  [ "$take" = take ] && set -- "$@" --take
  exec "$keeper" "$@" -- claude attach "$short"
fi
wait_for_size
# `claude attach` runs as a job of its own, so it gets the terminal and Zed
# sees `claude` as the tab's program, and this script goes on after it ends.
[ -t 0 ] && set -m
if tmux_keeps; then
  printf '\033]0;%s\007' "$title"
  keep "$short" "$title"
fi
while :; do
  if [ "$take" = take ]; then
    for client in $(zed_clients "$short"); do
      kill "$client" 2>/dev/null
    done
  elif [ -n "$(zed_clients "$short")" ]; then
    watch
    take=take
    continue
  fi
  printf '\033]0;%s\007' "$title"
  claude attach "$short"
  status=$?
  # Another tab took the session over and ended this `claude attach`; the
  # session runs on. Ctrl+Z here ends with 0, and the tab goes.
  if [ "$status" -ne 143 ] ||
    ! claude agents --json 2>/dev/null | tr -d ' \n' | grep -q "\"id\":\"$short\""; then
    exit "$status"
  fi
  watch
  take=take
done
