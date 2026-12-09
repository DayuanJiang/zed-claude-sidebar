# Shows a terminal the sidebar started, on an SSH host. `new <id>` starts a
# shell in this folder, `open <id>` shows terminal <id> where it runs (`take`
# after it: here also while another tab shows it), and `again <id>` shows it
# once more after the connection dropped. Then come the `zed-term` program
# in ~/.cache/zed-term/bin that keeps the terminal (`-` without one), the
# Zed installation and process, the tab's id, and the lines of scrollback a
# new terminal keeps. `zed-term` keeps the
# shell while no tab shows it, and gives a tab that opens later the screen
# and scrollback as they are; it records the terminal in
# ~/.cache/zed-term/kept/<id>. Without it, the shell runs in this tab,
# recorded in ~/.cache/zed-term/running/<id>; see `READ_SH` in the sessions
# crate. Terminals from before 2026-11-06 can run in a tmux server, which
# `open` and `again` attach to. The sidebar checks every argument before
# it puts it in the command line.
mode=$1
id=$2
keeper=${3:--}
install=$4
process=$5
tab=$6
scrollback=${7:-10000}
take=$8
# The sidebar tells this script by its title while it runs.
printf '\033]0;terminal\007'
state=$HOME/.cache/zed-term
folder=$state/tmux
socket=$folder/$id

# A tab Zed hasn't drawn yet, as one behind others after a restart, has a
# terminal of 0 by 0, the size a terminal has until someone sets one.
# `zed-term` connects such a tab at once and keeps the terminal's size, and
# a shell takes 80 by 24 until it gets one. A tmux client would give the
# terminal its size, so it waits until Zed draws the tab, as when you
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

# A note in place of the terminal, until Enter closes the tab. The title
# tells the sidebar the tab doesn't show the terminal.
note() {
  printf '\033]0;terminal (message)\007'
  printf '%s\nPress Enter to close.' "$1"
  read -r _
  exit 0
}

fail() {
  printf "The terminal couldn't start:\n%s\n" "$1"
  exit 1
}

# Records this shell, then runs it: `exec` keeps the pid the record has.
# shellcheck disable=SC2016
run_shell='id=$1 state=$2
mkdir -p "$state/running" || exit 1
printf "%s\n%s\n%s\n-\n" "$$" "$PWD" "$(date +%s)" > "$state/running/$id.tmp" &&
  mv "$state/running/$id.tmp" "$state/running/$id"
exec "${SHELL:-/bin/sh}" -l'

# The terminals Zed started before 2026-11-06 can run in a tmux server of
# their own named <id>; these show them while they last.

# Attaches to terminal $id when its tmux server runs.
attach() {
  tmux -S "$socket" has-session 2> /dev/null || return 1
  unset TMUX TMUX_PANE
  exec tmux -S "$socket" attach
}

# Prints the output the terminal had before its screen now, which tmux keeps
# (`history-limit`) but doesn't send a client that attaches, into this
# tab's scrollback; then empty lines as tall as the tab, as tmux clears the
# screen as it attaches, and the last of it would go.
earlier_output() {
  tmux -S "$socket" has-session 2> /dev/null || return 0
  lines=$(tmux -S "$socket" display-message -p -t main '#{history_size}' 2> /dev/null)
  [ "${lines:-0}" -gt 0 ] 2> /dev/null || return 0
  tmux -S "$socket" capture-pane -p -e -J -S - -E -1 -t main 2> /dev/null
  rows=$(stty size 2> /dev/null)
  rows=${rows%% *}
  while [ "${rows:-0}" -gt 0 ]; do
    echo
    rows=$((rows - 1))
  done
}

# Whether the record of terminal $id names a shell that still runs.
runs() {
  pid=$(sed -n 1p "$state/running/$id" 2> /dev/null)
  [ -n "$pid" ] && kill -0 "$pid" 2> /dev/null
}

# zed-term keeps a new terminal, and shows one it keeps through the program
# that keeps it (its record's sixth line), which speaks its version.
set -- attach "$id" --install "$install" --process "$process" --tab "$tab"
bin=$state/bin/$keeper
if [ "$mode" = new ]; then
  [ "$keeper" != - ] && [ -x "$bin" ] && exec "$bin" "$@" --new --scrollback "$scrollback"
elif [ -f "$state/kept/$id" ]; then
  kept=$(sed -n 6p "$state/kept/$id")
  [ "$mode" = again ] && set -- "$@" --again
  [ "$take" = take ] && set -- "$@" --take
  [ -x "$kept" ] && exec "$kept" "$@"
fi

case $mode in
  new)
    exec sh -c "$run_shell" shell "$id" "$state"
    ;;
  open)
    # A new tab: one whose connection dropped keeps its scrollback (`again`).
    wait_for_size
    earlier_output
    attach
    runs && note "This terminal runs in another tab and ends with it."
    note "This terminal ended. Start a new one with >_ on its project."
    ;;
  again)
    wait_for_size
    attach
    note "This terminal ended while the connection was away."
    ;;
  *)
    fail "unknown mode $mode"
    ;;
esac
