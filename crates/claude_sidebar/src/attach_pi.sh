# Shows a pi session in this terminal. `new <id>` starts a new session
# with that id, `open <id>` the session, or shows it where it runs, `fork
# <new id> <attach name> <id>` a copy of session <id>, and `again <id>
# <attach name>` shows it once more after the connection dropped, starting it
# only when it went down with its host, as in the host's daily reboot. On an
# SSH host where the sidebar put its `zed-term` (it names it in
# ZED_TERM_KEEPER, with the tab's ids in ZED_TERM_INSTALL,
# ZED_TERM_PROCESS and ZED_TERM_TAB, and ZED_TERM_TAKE=1 after a click), pi
# runs under `zed-term` named <attach name>, which every Zed tab of the
# session connects to, one showing it at a time, and goes on while their
# connection is away; otherwise, with tmux 3.4 or newer, in a tmux server
# of its own named <attach name>, which every Zed tab of the session
# attaches to. The sidebar checks every argument before it puts it in the
# command line.
mode=$1
id=$2
keep=$3
source_id=$4
# The sidebar tells this script by its title while it runs, also while pi
# starts.
printf '\033]0;pi\007'
# The sidebar's extension puts the box in place of pi's input line and footer.
export ZED_PI_BOX=1

# A tab Zed hasn't drawn yet, as one behind others after a restart, has a
# terminal of 0 by 0, the size a terminal has until someone sets one.
# `zed-term` connects such a tab at once and keeps the session's size. pi
# in this tab without it takes the terminal's size, also for every other
# terminal attached to it, so it waits until Zed draws the tab, as when you
# switch to it, and the size stays for 0.1 seconds, as Zed sizes a tab in
# steps.
wait_for_size() {
  last=
  while size=$(stty size 2>/dev/null); do
    [ "$size" != "0 0" ] && [ "$size" = "$last" ] && return
    last=$size
    sleep 0.1
  done
}

# A note in place of the session, until Enter closes the tab. The title
# tells the sidebar the tab doesn't show the session.
note() {
  printf '\033]0;pi (message)\007'
  printf '%s\nPress Enter to close.' "$1"
  read -r _
  exit 0
}

fail() {
  printf "pi couldn't start:\n%s\n" "$1"
  exit 1
}

program=$(command -v pi 2>/dev/null)
for candidate in "$HOME/.pi/agent/bin/pi" "$HOME/bin/pi" "$HOME/.local/bin/pi"; do
  [ -n "$program" ] && break
  [ -x "$candidate" ] && program=$candidate
done
[ -n "$program" ] || fail "pi isn't installed here."
dir=${PI_CODING_AGENT_DIR:-$HOME/.pi/agent}
sessions=$PI_CODING_AGENT_SESSION_DIR
if [ -z "$sessions" ] && [ -f "$dir/settings.json" ]; then
  sessions=$(sed -n 's/.*"sessionDir": *"\(\/[^"]*\)".*/\1/p' "$dir/settings.json" | head -n 1)
fi

# The file of session $1, in the folder pi keeps sessions in.
session_file() {
  case $sessions in
    /*) set -- "$sessions"/*_"$1".jsonl ;;
    *) set -- "$dir"/sessions/*/*_"$1".jsonl ;;
  esac
  [ -f "$1" ] && printf '%s\n' "$1"
}

# The running file of the pi that shows session $1 now, if one runs.
running_file() {
  for file in "$dir"/zed/running/*.json; do
    [ -f "$file" ] || continue
    grep -q "\"sessionId\":\"$1\"" "$file" || continue
    pid=${file##*/}
    pid=${pid%.json}
    kill -0 "$pid" 2>/dev/null || continue
    # After a reboot the pid can be another program's.
    start=$(sed -n 's/.*"procStart": *"\{0,1\}\([0-9][0-9]*\).*/\1/p' "$file")
    if [ -n "$start" ] && [ -r "/proc/$pid/stat" ] &&
      [ "$(sed 's/.*) //' "/proc/$pid/stat" | cut -d' ' -f20)" != "$start" ]; then
      continue
    fi
    printf '%s\n' "$file"
    return 0
  done
  return 1
}

field() {
  sed -n "s/.*\"$1\":\"\\([^\"]*\\)\".*/\\1/p" "$2" | head -n 1
}

# Whether session $1, kept as $2, went down with its host, as in the host's
# daily reboot: no pi shows it, while what kept it is still there, the
# record of its `zed-term` or the socket of its tmux server, which pi's own
# exit and Stop remove. Its running file can't tell, as the host's reader
# removes those of pis that are gone, also before this tab connects again.
went_down() {
  running_file "$1" > /dev/null && return 1
  [ "$2" != - ] || return 1
  [ -f "$HOME/.cache/zed-term/kept/$2" ] && return 0
  socket=$HOME/.cache/zed-pi/tmux/$2
  [ -S "$socket" ] && ! tmux -S "$socket" has-session 2> /dev/null
}

# pi runs in a tmux server of the session's own on an SSH host, where the
# script runs from its file in `~/.cache/zed-sidebar` (in a tab on this Mac
# it runs as the file `.../pi/attach.sh`, and Zed's own quit ends it), with
# tmux 3.4 or newer.
tmux_keeps() {
  case $0 in */attach.sh) return 1 ;; esac
  [ "$keep" != - ] || return 1
  version=$(tmux -V 2>/dev/null) || return 1
  version=${version#tmux }
  version=${version#next-}
  major=${version%%.*}
  minor=$(printf '%s' "${version#*.}" | sed 's/[^0-9].*//')
  case $major$minor in '' | *[!0-9]*) return 1 ;; esac
  [ "$major" -gt 3 ] || { [ "$major" -eq 3 ] && [ "$minor" -ge 4 ]; }
}

# Attaches to the tmux server $1, starting it with pi and the arguments
# after it when it doesn't run. While no client is attached for 7 days in a
# row (`ZED_CLAUDE_KEEP_UNWATCHED` seconds) and pi doesn't work, the server
# ends, as a Mac that never comes back would keep it forever. Nothing of
# tmux shows: no keys of its own, no status line.
keep() {
  name=$1
  shift
  folder=$HOME/.cache/zed-pi/tmux
  mkdir -p "$folder" && chmod 700 "$folder" || fail "couldn't make $folder"
  socket=$folder/$name
  conf=$folder/tmux.conf
  # Each start gets a server of its own name, whose socket stays once it
  # ended; those of servers that ended over an hour ago go.
  find "$folder" -name 'pi-*' -type s -mmin +60 2> /dev/null | while read -r old; do
    tmux -S "$old" has-session 2> /dev/null || rm -f "$old"
  done
  {
    printf '%s\n' 'set -gq prefix None' 'set -gq prefix2 None' \
      'unbind -aq -T prefix' 'unbind -aq -T root' 'unbind -aq -T copy-mode' \
      'unbind -aq -T copy-mode-vi' 'set -gq status off' 'set -gq mouse off' \
      'set -gq focus-events on' 'set -gq window-size latest' 'set -gq escape-time 0' \
      'set -gq set-titles on' "set -gq set-titles-string '#{pane_title}'" \
      'set -gq allow-passthrough on' 'set -gq set-clipboard on' 'set -gq extended-keys on' \
      'set -gq history-limit 2000' 'set -gq remain-on-exit off' \
      "set -gqa terminal-features ',xterm*:RGB:hyperlinks:sync:extkeys'"
    # pi tells Shift+Enter from Enter only with this format (pi's tmux.md).
    [ "$major" -gt 3 ] || [ "$minor" -ge 5 ] && printf '%s\n' 'set -gq extended-keys-format csi-u'
    infocmp tmux-256color > /dev/null 2>&1 || printf '%s\n' 'set -gq default-terminal screen-256color'
  } > "$conf.$$" && mv "$conf.$$" "$conf" || fail "couldn't write $conf"
  # shellcheck disable=SC2016
  keeper='name=$1 socket=$2 dir=$3
shift 3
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
      continue
    fi
    unwatched=$((unwatched + step))
    [ "$unwatched" -ge "$limit" ] || continue
    working=
    for file in "$dir"/zed/running/*.json; do
      grep -q "\"keep\":\"$name\"" "$file" 2> /dev/null &&
        grep -q "\"state\":\"working\"" "$file" && working=1
    done
    [ -n "$working" ] || exec tmux -S "$socket" kill-server
  done
) < /dev/null > /dev/null 2>&1 &
watcher=$!
unset TMUX TMUX_PANE
ZED_PI_KEEP=$name ZED_KEEP_SOCKET=$socket "$@"
code=$?
kill "$watcher" 2> /dev/null
exit "$code"'
  printf '\033]0;pi %s\007' "$name"
  exec tmux -S "$socket" -f "$conf" new-session -A -s main sh -c "$keeper" keeper "$name" "$socket" "$dir" "$@"
}

# The `zed-term` that keeps pi session $1, or would: the one that keeps it
# already, which speaks its version, or the sidebar's.
keeper_for() {
  [ -n "$ZED_TERM_KEEPER" ] && [ "$1" != - ] || return 1
  keeper=$(sed -n 6p "$HOME/.cache/zed-term/kept/$1" 2>/dev/null)
  [ -x "$keeper" ] || keeper=$HOME/.cache/zed-term/bin/$ZED_TERM_KEEPER
  [ -x "$keeper" ]
}

# Shows pi session $1, which `zed-term` keeps; with the arguments after it,
# starts pi with them when it doesn't run.
keeper_attach() {
  name=$1
  shift
  keeper_for "$name" || return 1
  take=
  [ "$ZED_TERM_TAKE" = 1 ] && take=--take
  if [ "$#" -eq 0 ]; then
    [ -f "$HOME/.cache/zed-term/kept/$name" ] || return 1
    # shellcheck disable=SC2086
    exec "$keeper" attach "$name" --install "$ZED_TERM_INSTALL" --process "$ZED_TERM_PROCESS" \
      --tab "$ZED_TERM_TAB" --kind pi --pass-exit $take
  fi
  export ZED_PI_KEEP=$name
  # shellcheck disable=SC2086
  exec "$keeper" attach "$name" --install "$ZED_TERM_INSTALL" --process "$ZED_TERM_PROCESS" \
    --tab "$ZED_TERM_TAB" --new --kind pi --title "pi $name" --pass-exit \
    --scrollback "${ZED_TERM_SCROLLBACK:-10000}" $take -- "$@"
}

# Runs pi with these arguments, under `zed-term` or in its tmux server when
# that keeps it.
run() {
  keeper_attach "$keep" "$program" "$@"
  wait_for_size
  if tmux_keeps; then
    keep "$keep" "$program" "$@"
  fi
  exec "$program" "$@"
}

# Shows the session where it runs now, if it does.
show_running() {
  file=$(running_file "$1") || return 1
  name=$(field keep "$file")
  [ -n "$name" ] && keeper_attach "$name"
  wait_for_size
  if [ -n "$name" ] && [ -S "$HOME/.cache/zed-pi/tmux/$name" ] &&
    tmux -S "$HOME/.cache/zed-pi/tmux/$name" has-session 2> /dev/null; then
    printf '\033]0;pi %s\007' "$name"
    exec tmux -S "$HOME/.cache/zed-pi/tmux/$name" attach
  fi
  pane=$(field tmux "$file")
  pane_socket=$(field tmuxSocket "$file")
  if [ -n "$pane" ] && [ -n "$pane_socket" ] &&
    tmux -S "$pane_socket" has-session -t "=${pane%%:*}" 2> /dev/null; then
    # A session of its own in the same tmux group shows the window without
    # moving the other terminals of that tmux session, and goes away when
    # this tab closes.
    window=${pane#*:}
    exec tmux -S "$pane_socket" new-session -t "=${pane%%:*}" \; set-option destroy-unattached on \; \
      select-window -t "${window%%.*}" \; select-pane -t "${window#*.}"
  fi
  note "This session is running in another terminal. Quit pi there, then open it again from the sidebar."
}

# Moves to the folder of session file $1, as pi keeps a session with its
# folder and would offer to fork it from another one.
go_to_folder() {
  folder=$(head -n 1 "$1" | sed -n 's/.*"cwd":"\([^"]*\)".*/\1/p')
  [ -d "$folder" ] || note "The folder of this session, $folder, is gone."
  cd "$folder" || fail "couldn't go to $folder"
}

case $mode in
  new)
    run --session-id "$id"
    ;;
  open)
    show_running "$id"
    file=$(session_file "$id")
    if [ -n "$file" ]; then
      go_to_folder "$file"
      run --session "$file"
    fi
    # A session that has no file yet, as a new tab's before its first message.
    run --session-id "$id"
    ;;
  fork)
    file=$(session_file "$source_id")
    [ -n "$file" ] || note "The session to fork, $source_id, is gone."
    go_to_folder "$file"
    run --fork "$file" --session-id "$id"
    ;;
  again)
    # First, as showing what kept it would only say the terminal ended.
    if went_down "$id" "$keep" && file=$(session_file "$id"); then
      go_to_folder "$file"
      run --session "$file"
    fi
    keeper_attach "$keep"
    wait_for_size
    if [ "$keep" != - ] && tmux -S "$HOME/.cache/zed-pi/tmux/$keep" has-session 2> /dev/null; then
      printf '\033]0;pi %s\007' "$keep"
      exec tmux -S "$HOME/.cache/zed-pi/tmux/$keep" attach
    fi
    show_running "$id"
    note "This session stopped while the connection was away. Open it again from the sidebar."
    ;;
  *)
    fail "unknown mode $mode"
    ;;
esac
