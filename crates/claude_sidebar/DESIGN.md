# Claude sidebar design

This document describes how the Claude sidebar of this Zed fork works: where it
reads sessions from, how it decides which terminal tab shows a session, and
what happens for every kind of session when you click it, close its tab, stop
it, restart Zed or lose the connection. The behavior tables in
[Behavior by event](#behavior-by-event) are the reference for those
questions. [Known gaps](#known-gaps) lists the cases the code does not handle
yet.

Last checked against the code: 2026-10-18, uncommitted tree on top of commit
`869b558594`. Last checked end to end:
2026-10-15, 84 cases in a GUI run on the devbox before the fixes, and the
affected cases again after each of five rounds of fixes (see [Tests](#tests)).

## Keeping this document current

* Read this document before changing `crates/claude_sidebar` or
  `crates/claude_sessions`.
* A change that alters what the sidebar does updates this document in the same
  change: the affected rows of the behavior tables, the gap list, and the test
  names. New kinds of sessions or new events get their own rows.
* When a fix closes a gap, move it out of [Known gaps](#known-gaps) and into
  the tables, with the test that covers it.
* When you find that this document and the code disagree, fix whichever one
  is wrong and say so in the change description.
* Update the "Last checked against the code" date above when you check the
  whole document.

## Terms

* **Session**: one Claude Code conversation, named by its session id (a
  UUID). Its transcript is the file
  `~/.claude/projects/<folder>/<session id>.jsonl` on the machine where it
  ran, where `<folder>` is the session's starting folder with every character
  other than an ASCII letter or digit replaced by `-`.
* **Claude process**: a running `claude` program. It shows one session at a
  time. The commands `/clear` and `/resume` inside Claude switch the process
  to another session id while its process id (pid) stays the same.
* **Registry file**: `~/.claude/sessions/<pid>.json`, which every running
  Claude writes. The sidebar reads the pid, session id, folder, kind
  (`interactive` or `bg`), entrypoint (`cli` for a session you type in), the
  start time (`startedAt`, and `procStart` on Linux, to tell a reused pid),
  status and what it waits for, when the status changed, a name, the job id of
  a background session, and the tmux pane when Claude runs in tmux.
* **Background session**: a session started with `claude --bg`. It runs
  without a terminal, and any terminal can show it with
  `claude attach <job id>`. Pressing Ctrl+Z in such a terminal detaches the
  terminal and leaves the session running. Unix hosts let several terminals
  show the same background session at once; on Windows a new terminal takes it
  over and the previous one is dropped. Zed's own tabs show a background
  session one at a time everywhere: a click takes it from the others, which
  watch until Enter (see [The attach scripts](#the-attach-scripts)).
* **Plain session**: a `claude` that the sidebar's `zed-term` keeps, which
  is what the sidebar starts since 2026-11-26 where it has `zed-term`
  ([Plain sessions](#plain-sessions)). Claude Code knows it as an
  interactive session; the sidebar treats it as it treats a background
  session: tabs attach to it, and it runs without one. What this document
  says of a background session and of `claude attach`, `claude stop` and a
  job holds for the background sessions started before, and for machines
  without `zed-term`.
* **Job id**: the 8 character id that `claude attach`, `claude stop` and
  `claude rm` take. Claude Code gives it to a background session when it
  starts, from the start of its session id, and keeps it after `/clear` moves
  the job on to a new session id.
* **Interactive session**: a `claude` that runs as the program of one
  terminal. Only that terminal shows it, except in tmux, where the sidebar's
  tab can join the same tmux session.
* **Host**: the machine Claude runs on. *Local* means the Mac that runs Zed.
  An *SSH host* is the machine of a Zed remote project (SSH connection), either
  a *Unix host* (Linux or macOS) or a *Windows host*.
* **Link**: the sidebar's record that a terminal tab shows a given session.
  It lives in `ClaudeSidebar::session_terminals`, one map per window, with
  the session's runner in `session_runners`.
* **Runner**: what shows a session in a tab and stays the same when `/clear`
  or `/resume` moves the tab on to another session id: the job id of a
  background session, or the pid and start time of an interactive `claude`
  (`Runner`).
* **Attach script**: the script the sidebar runs in a new tab to show a
  session: `attach.sh` on Unix hosts and locally, `attach.ps1` on Windows
  hosts.
* **Session started ahead**: a new Claude session the sidebar starts on an
  SSH host, or on this machine, when the pointer comes to rest on a
  project's "+", before the click, which then finds it started (`ready.sh`,
  see
  [New session and fork](#new-session-and-fork)).
* **Preview**: a local tab that shows a session's conversation without
  starting Claude. Claude starts when you send a message in it.
* **ACP adapter**: Claude's Agent Client Protocol adapter, the program Zed's
  Agent Panel talks to. The sidebar asks it for the earlier sessions of an SSH
  folder.

Every session the sidebar starts runs with `--dangerously-skip-permissions`,
so Claude never asks for permission in it.

The design relies on these behaviors of Claude Code itself, seen with versions
2.1.296 to 2.1.300 and not checkable in this repository: `/clear` and
`/resume` keep the process and its pid; a background job keeps its job id
after `/clear`; Ctrl+Z detaches a terminal from a background session; Unix
hosts let several terminals attach to one background session while Windows
drops the earlier one; Claude titles its terminal "✳ Claude Code" when it
starts and right after `/clear`, and "✳ <AI title>" once the session has an
AI title; the registry name of an interactive session is generated from its
folder (such as `alpha-78`, `"nameSource":"derived"`), and that of a session
started with `claude --bg "<prompt>"` is the prompt; `/exit` in a terminal
attached to a background session detaches it and opens Claude's list of
sessions; that list claims a spare background process whose registry file
says `"spare": true`.

## Code map

| File | What it does |
|---|---|
| `crates/claude_sessions/src/claude_sessions.rs` | The session store, one per Zed app. Scans local transcripts and registry files, holds the lists read from SSH hosts, merges them, and parses `claude agents --json`. |
| `crates/claude_index/src/claude_index.rs` | The index of what you and Claude wrote in the transcripts, on the machine that holds them, and the search of it, for the search window and the search box (see [The search window](#the-search-window)). It depends on nothing of Zed's: Zed uses it for this machine, and `zed-term` on an SSH host (`crates/zed_term/src/search.rs`, `zed-term search` and `zed-term index`). |
| `crates/claude_sidebar/src/claude_sidebar.rs` | The sidebar view of one window: list rows, clicks, links between rows and tabs, starting and stopping sessions, pop-ups, sounds, restoring tabs after a restart, and the close prompts. |
| `crates/claude_sidebar/src/remote.rs` | Reading SSH hosts through Zed's connection: running sessions, transcript ends, earlier sessions through the ACP adapter, the cache of SSH folders, stopping sessions on a host, and building the attach command for a host. |
| `crates/claude_sidebar/src/attach.sh` | Shows a session in a terminal on a Unix host or locally: `new`, `fork <id>`, `open <id>` (with `take` after a click), plus the "watching" screen while another Zed tab shows the session; on an SSH host where the sidebar put its `zed-term`, and on this machine when Zed carries one for it (since 2026-11-06 in the afternoon), runs `claude attach` under it (`keeper_keeps`, since 2026-11-06), else with tmux 3.4 on the host in a tmux server of the job's own (`keep`). |
| `crates/claude_sidebar/src/launch.sh` | Starts a plain Claude as the program `zed-term` keeps: a new session, a copy, or one that ran before with its permission mode, with the hooks that tell how its turns ended ([Plain sessions](#plain-sessions)). |
| `crates/claude_sidebar/src/ready.sh` | Starts a session on a Unix SSH host ahead of the click on "+" and ends it when no click took it (`remote::start_ready_session`). |
| `crates/claude_sidebar/src/attach.ps1` | The same for Windows hosts, plus the "watching" mode after another terminal took the session over. |
| `crates/claude_sidebar/src/preview.rs` | Lays out a local transcript the way Claude Code shows it, and the zsh script that starts Claude with the first message you type. |
| `crates/claude_sidebar/src/input_box.rs` | The message box below a Claude tab (see [The message box](#the-message-box)): reading Claude's input row off the screen, sending, the button, history, drafts, the mode and model menus, images and files. |
| `crates/claude_sidebar/src/session_switcher.rs` | The Ctrl-Tab switcher: the sessions you looked at last, newest first (see [The list](#the-list)). |
| `crates/claude_sidebar/src/search_window.rs` | The search window: projects by name, sessions by title, and sessions by what you and Claude wrote in them (see [The search window](#the-search-window)). |
| `crates/claude_sidebar/src/project_icons.rs` | The icons of the projects you use often: reading them from `~/.claude/project-icons` on each machine and asking Claude for a missing one (see [The list](#the-list)). |
| `crates/claude_sidebar/src/commands.rs` | The slash commands and models of a folder, from Claude Code's `initialize` answer, plus the commands only its terminal interface has. |
| `crates/claude_sessions/src/agent.rs` | The agents the sidebar knows (`Agent`: Claude, pi) and what differs between them on the data side: names, the mark before a row's title, the local scan, which buttons the box shows, how a message reaches the agent (`Channel`). With `agent_driver.rs`, the only place that matches on the agent (see [pi sessions](#pi-sessions)). |
| `crates/claude_sessions/src/pi.rs` | pi's session files and the running files of its extension: parsing, the local scan read from where the last one ended, the folders pi keeps sessions in. |
| `crates/claude_sidebar/src/agent_driver.rs` | What differs between the agents on the driving side: telling their tabs apart, starting, opening, forking, reconnecting, stopping and counting viewers, reading what runs on a host, listing a folder, handing a message to the agent. The Claude branch calls the code of the other files. |
| `crates/claude_sidebar/src/pi_driver.rs` | pi on a machine: finding it and installing the extension, reading its running files, listing a folder's pi sessions, stopping, the inbox. |
| `crates/claude_sidebar/src/attach_pi.sh` | Shows a pi session in a terminal: `new`, `open`, `fork`, `again`; on an SSH host, and on this machine when Zed carries one for it, under the sidebar's `zed-term` (`keeper_attach`, since 2026-11-06), else with tmux 3.4 in a tmux server of the session's own. |
| `crates/claude_sessions/src/terminal.rs` | The records of the terminals the sidebar started, and the script that reads them with what each shell runs (`READ_SH`), here and on SSH hosts. |
| `crates/claude_sidebar/src/terminal_driver.rs` | Terminals on the driving side: telling their tabs apart, reading a host's, stopping one, counting its viewers, recording one here. |
| `crates/claude_sidebar/src/attach_term.sh` | Shows a terminal on an SSH host: `new`, `open` (with `take` after a click), `again`; runs `zed-term attach` when the host has the sidebar's `zed-term`, else, as before 2026-11-06, a tmux server of its own with tmux 3.4. |
| `crates/zed_term` | `zed-term`, the program that keeps a terminal's shell on an SSH host with a copy of its screen in alacritty, and shows it in tabs ([Terminals](#terminals)). `snapshot.rs` writes the copy as escape sequences, `keeper.rs` runs the shell, `attach.rs` the tab's end, `protocol.rs` what goes between them, `claude.rs` the state files of plain Claudes and the commands that open one (`zed-term claude`, `claude-recover`), `turn.rs` the hooks that tell how a plain Claude's turn ended (`zed-term turn`, `judge`). `vendor/alacritty_terminal` and `vendor/vte` are the copies of alacritty and its parser both it and Zed build with. |
| `crates/claude_sidebar/src/zed-sidebar.ts` | The pi extension Zed puts in pi's extensions folder: the running file, the inbox, the switch guard. |
| `crates/claude_sidebar/src/usage.rs` | The usage record: one line for each thing you do in the sidebar or a message box and for what the sidebar shows by itself (see [The usage record](#the-usage-record)). |
| `crates/claude_sidebar/src/control.rs` | The socket behind `zed claude <command>` (see [The command line](#the-command-line)): parsing a command and running it with the code of the row, button, box or tab it stands for. |

Other places that belong to the sidebar:

* `crates/zed/src/zed.rs` creates one `ClaudeSidebar` per window and
  registers it as the window's sidebar, in place of Zed's own threads
  sidebar.
* `crates/cli/src/main.rs` hands `zed claude ...` to the socket of the
  running Zed and prints what comes back (`mod claude`).
* `crates/zed/src/main.rs` calls `claude_sidebar::init`, and removes the
  Claude Code identity variables listed in `INHERITED_SESSION_VARS` from Zed's
  environment, so a `claude` started in Zed's terminals registers itself as
  running. `crates/zed/src/zed/open_listener.rs` removes them too.
* `crates/workspace/src/workspace.rs` holds the `ConfirmClose` hook that the
  sidebar fills with its prompt for busy sessions. It also gives a second
  window on an SSH folder (`own_remote_workspace`) or a local folder
  (`new_local_with_saved_workspace`) a saved workspace of its own, skipping
  those other windows show or wait for (`workspaces_kept_elsewhere`) and
  those another open is choosing (`OpeningWorkspaces`), opens a saved
  workspace by its id
  (`OpenOptions::workspace_id`), tells whether Zed has brought back the
  windows of the last session (`session_restored`), opens an SSH project
  behind the one in front when asked to (`OpenMode::Add`,
  `open_remote_project_with_existing_connection_in`), and leaves the keys
  where they are while a project behind is made and its saved panes come
  back (`focus_if_shown`, since 2026-11-19, see "Closing the window,
  quitting and starting Zed");
  `crates/workspace/src/persistence.rs`
  drops the old index of one saved workspace per folder and host
  (`ix_workspaces_location`) when it saves a workspace, keeps the saved rows
  of other windows with the same folder (`save_workspace`) and lists them
  (`remote_workspace_ids_for_roots`, without the last session's while its
  windows come back), and saves the saved workspace of each project group
  of a window (`SerializedProjectGroup::workspace_id` in
  `persistence/model.rs`);
  `crates/workspace/src/multi_workspace.rs` keeps a saved workspace bound to
  the window's session when the project that leaves the window shares it
  with another project there or the project taking its place will open with
  it (`keeps_saved_workspace`, used by `detach_workspace` and by
  `prepare_to_close` for a removal), and remembers the saved workspaces of
  the window's project groups, SSH and local, from last time
  (`remember_group_workspaces`, `take_saved_workspace_for`,
  `waiting_group_workspaces`);
  `crates/remote_connection/src/remote_connection.rs` types a key the
  sidebar moves into a connection prompt into its answer
  (`RemoteConnectionPrompt::type_into_answer`), tells whether a prompt
  holds the keys and whether its connection still runs (`holds_the_keys`,
  `connection_running`), takes the focus back to its answer while it holds
  the keys (`focus_guard`), refuses a second connection once it holds a
  cancel (`set_cancellation_tx`), and finds the prompt of the window's
  project in front that holds the keys, whatever dialog shows it
  (`prompt_holding_keys`, from the prompts that asked, `AskedPrompts`; an
  answer holds them for `ANSWER_HOLDS_KEYS`; `answer_focus_handle`), and
  learns from what makes its dialog where it shows (`show_on`; `hide` for
  a prompt Remote Projects doesn't show);
  `crates/recent_projects/src/disconnected_overlay.rs` has Zed's Reconnect
  open the project again with its saved workspace, and lets another open
  of the project put its overlay away and back (`dismiss_for_reopen`,
  `show_again`); `crates/recent_projects/src/remote_connections.rs` clears
  the mark of a project being opened anew also when that open is dropped
  midway (`ReopenMark`), and `remote_servers.rs` marks the one prompt
  Remote Projects shows each time it draws (`mark_shown_prompt`); and
  `crates/zed/src/main.rs` brings each SSH
  window of the last session back with its own saved workspace and marks
  when that is done (`mark_session_restored`), also at once when Zed starts
  with folders or a link to open, which bring back none of them, as does
  `open_workspaces` in `crates/zed/src/zed/open_listener.rs` when the CLI
  opens folders, unless a restore is under way (`mark_session_restoring`
  at its start, `mark_session_restore_ended` at its end,
  `mark_session_restored_unless_restoring`; see
  [Several windows and Macs](#several-windows-and-macs));
  `find_existing_workspace` in `workspace.rs` looks at the window that asks
  first, and takes the newer of two projects of one window that match as
  well.
* `crates/remote/src/remote_client.rs` has `RemoteClient::retry_now` (ends
  the wait between attempts to connect again, for a click and when the Mac
  wakes, `on_system_wake`), `last_error` and `server_not_running`, for the
  host's header.
* `crates/terminal/src/terminal.rs` has `exit_code` (255 from an `ssh` whose
  connection dropped), `set_task_label` (renames an SSH
  session's tab), `set_title_override` (titles a local session's tab),
  `set_restorable` (keeps a local session's tab from coming back as a bare
  shell; `crates/terminal_view/src/persistence.rs` skips such tabs when it
  saves the window), `keyboard_input_sent`, `shell_pid` (the tab's shell,
  see the link rules for local sessions; `crates/terminal/src/pty_info.rs`
  finds it), and for tests `take_input_log`.
* `crates/terminal_view/src/terminal_panel.rs` makes `add_terminal_shell`
  public for the sidebar, and tells whether the panel is still bringing back
  its tabs (`is_restoring`). `crates/terminal_view/src/persistence.rs` saves
  no pane that held only tabs which aren't saved. Since 2026-11-13 the panel
  asks a starter the sidebar sets (`set_shell_starter`) for the shells it
  starts itself: the one for `workspace::NewTerminal`, and the one a panel
  gets that opened without a terminal (`set_active`, `finish_restoration`);
  and a panel saved without a tab brings nothing back
  (`SerializedTerminalPanel::has_no_tabs`), where it got a plain shell for
  its blank pane before, so that this shell comes from the starter too. See
  [Terminals](#terminals).
* `crates/recent_projects/src/remote_connections.rs` notes the project a new
  window shows only while it connects to its host
  (`is_connecting_stand_in`): a local one without a folder, which is no
  project to list or to start a terminal for.
* `crates/terminal/src/alacritty.rs` writes a task's end summary below the
  rows the program left (such as Claude Code's footer under its input row)
  and clears each of its lines first (`append_text_to_term`).
* `crates/agent_ui/src/ui/agent_notification.rs` has `view_on_click`, used by
  the sidebar's pop-ups.
* The message box: `crates/terminal_view/src/input_box.rs` puts a view below
  a terminal (`InputArea`), leaves the terminal's bottom rows out of view
  (`BottomClip`), routes dropped files and the text typed or pasted into
  the terminal to the view (`InputArea::on_text`), tells it the keys the
  terminal sends (`InputArea::on_key`) and has
  `terminal::ToggleInputFocus` (Ctrl+G) and the plain box any terminal can
  show (`terminal::ToggleInputBox`); `crates/terminal_view/src/terminal_view.rs`
  tells whether the box was there when the terminal was last drawn
  (`TerminalView::sized_with_input`) and gives a terminal with the box the
  `input_area` key context, for Ctrl-Tab;
  `crates/terminal_view/src/terminal_element.rs` draws an input method's
  composition above the box while the box hides the cursor's row
  (`ime_bounds`);
  `crates/terminal_view/src/remote_upload.rs` stores the box's images and
  files on an SSH host, with a time limit;
  `crates/recent_projects/src/disconnected_overlay.rs` tells how long ago
  someone used this Mac (`seconds_since_input`) and whether that was in the
  last minute (`user_is_present`); in tests, also those of other crates
  (`test-support`), the idle time counts as unknown, so they don't depend on
  the Mac's idle time;
  `crates/terminal/src/terminal.rs` has
  `screen_bottom_rows`; `crates/agent_ui/src/message_editor.rs` has
  `new_with_edit_predictions`, `images` and `remove_mention`;
  `crates/editor/src/editor.rs` makes `disable_lsp_data` public and adds
  `set_show_tab_accept_marker`; `crates/agent_ui/src/message_editor.rs`
  has `draft_contents_now` (the message as it is, when its mentions have
  loaded) and shows edit predictions in the suggestion style;
  `crates/project/src/lsp_store.rs` doesn't ask an SSH host to register a
  buffer only this side has (the box's text), which the host answered with
  "buffer is not open";
  `crates/copilot/src/copilot_edit_prediction_delegate.rs` drops the request
  on its way when a prediction is discarded, so the box emptied by a send
  gets no late prediction (`test_copilot_answer_after_clearing_the_buffer`);
  `crates/copilot/src/copilot.rs` runs one Copilot server for every project
  and gives the server text around a buffer's own (`Copilot::set_hidden_text`,
  `test_buffer_hidden_text`, `test_buffer_hidden_text_after_language_change`);
  the default keymaps bind the box's keys (`ClaudeInputBox > Editor`).
* `crates/project/src/agent_server_store.rs` has the Zed servers of one host
  share the ACP adapter's folder (`lock_installation_dir`, `VERSIONS_IN_USE`,
  `version_is_in_use`) and look at the agent registry again when a project
  asks for the adapter (`handle_get_agent_server_command`), since 2026-11-18.
  See "The adapter's files" in [SSH hosts](#ssh-hosts).
* `crates/project_panel/src/project_panel.rs` adds "Open in Claude Sidebar" to
  folders, which dispatches `zed_actions::claude_sidebar::OpenFolder`
  (defined in `crates/zed_actions/src/lib.rs`).
* `assets/keymaps/default-macos.json` binds `cmd-alt-u` to
  `claude_sidebar::OpenNextWaitingSession` and `cmd-alt-n` to
  `claude_sidebar::NewSession` (`ctrl-alt-n` in the Linux keymap).

## Where session data comes from

### This machine

`ClaudeSessionStore` (in `claude_sessions.rs`) rescans when files in
`~/.claude/projects` change (300 ms after the change, `WATCH_LATENCY`, as a
transcript grows many times a second while Claude writes), when a registry
file in `~/.claude/sessions` changes (50 ms after the change,
`STATUS_WATCH_LATENCY`, and once more 250 ms later, `JOB_FILE_FOLLOWS`, for
the job file), and every 5 seconds, since a crashed Claude leaves its
registry file behind. A status change shows on its row about 60 ms after
Claude wrote it (300 ms before 2026-11-12; measured on a test instance with
`statlat.py`, see [Tests](#tests)). On macOS the scan every 5 seconds reads
what no watch tells of, which processes still run, their job files and what
the terminals run, and leaves the transcripts as last read (`Rescan::Running`,
since 2026-11-18); every twelfth one, once a minute, looks at the
transcripts too, for a watch that stopped telling (`FULL_SCAN_TICKS`).
Before, each of them read the size and time of every transcript: on the
idle Mac mini that was about 30 ms every 5 seconds, 38 of the 62 samples in
which any thread of Zed ran in a 10 s sample
(`a_scan_for_what_runs_leaves_the_transcripts_as_read`; not measured on a
Mac since). On Linux every scan reads the transcripts as before, as a watch
there covers `~/.claude/projects` without the project folders below it
(`WATCH_TELLS_OF_TRANSCRIPTS`), so a transcript's change shows with the next
scan for a registry change or within 5 seconds.

* **Transcripts** are read incrementally: only the bytes added since the last
  scan. The first scan after Zed starts reads every transcript from its
  start, so a scan with 8 or more changed transcripts reads up to 8 at a
  time (`scan_changed`, `FIRST_SCAN_THREADS`, since 2026-11-13): the
  MacBook's 341 transcripts, 1.7 GB, took 1.5 s one after another and 0.4 s
  that way on the devbox (`perf_first_scan`, run with
  `CLAUDE_PERF_PROJECTS=<folder>`); until it is done the list says
  "Loading sessions…". A transcript is listed when its first records say
  `"entrypoint":"cli"` (sessions of `claude -p` and SDK programs are left out)
  and it has a prompt. The title is the custom title or agent name, then the
  AI title, then the first prompt (titles and last prompts leave a
  mention's folders out, `@image-1.png`, as a pasted image's path filled
  a tab's title). The stats are the number of prompts you
  typed, the model, the context size, the last prompt, cost, lines changed,
  and the tool call that has no result yet (what Claude is doing), and when
  its last ScheduleWakeup has it go on by itself (`wakeup_at`, from the
  result's `toolUseResult.scheduledFor`; 0, from a call that stopped the
  wakeups, means none). A session
  whose first message also starts an older session is marked as a fork.
  Its original is the session that Claude Code names in the
  `forkedFrom.sessionId` of the records a fork copied (`/branch` writes it,
  by Claude Code 2.1.316's code, and the forks of SDK programs on the devbox
  have it; `claude --bg --resume <id> --fork-session`, as the sidebar's Fork
  runs it, didn't write it in 2.1.316), else the
  oldest session with the same first message, as a fork keeps the ids of the
  messages it copied (`reads_the_original_of_a_fork`, `marks_forks`). For a
  fork of a fork that `--fork-session` made, that is the first session of the
  chain, unless the sidebar started the fork and knows its original.
  A session whose last folder is one of the project's worktrees
  (`<project>/.claude/worktrees/<name>`) resumes there.
* **Registry files** tell which sessions run. A file counts when it is named
  after its pid, its kind, if given, is `interactive` or `bg`, its entrypoint,
  if given, is `cli`, and the process is alive. On macOS the process must also
  have started no later than 1 second after the session did, since a pid can
  be reused. If two processes claim one session, the one updated last wins.
  The version of Claude Code that runs the session (`version`, kept from
  its start) goes into the message box's screen reports.
* **Job files**: for a background session, `~/.claude/jobs/<job id>/state.json`
  tells how its latest turn went (`JobState`, `read_job_states`): `state`
  ("blocked" when it waits for you, "failed", "done", and also "working"
  after some turns that ended, so it tells nothing), `tempo` ("active"
  while the turn runs), `needs` (what it asks you, or asks you to do;
  "send a prompt to start" for a job that got no message yet), `detail` and
  `updatedAt`. Claude Code writes it within milliseconds of the registry
  file, before or after it; the files aren't watched, as the scans for a
  registry change (the second one 250 ms after the first, for a job file
  that came after) and the 5 second rescans read them. The store puts the wakeup
  time of each running session's transcript on its `LiveSession`
  (`wakeup_at`), so `has_work_left` tells a session that waits for one.
* A running session without a listed transcript (none yet, or one without a
  prompt) gets a row of its own, titled with its registry name once that name
  is neither its job id nor the start of its session id.

### SSH hosts

For every SSH project with one folder in a window, `remote::watch` keeps the
store's list for that folder current, through the project's own connection.
Commands run with the environment Zed read from the folder's login shell, so
a `claude` installed under the home folder is found.

What runs on a host is the same for every project on it, so one project per
host, the host's **reader**, reads it for all of them: it watches Claude's
files there, reads which sessions run, reads the ends of their transcripts and
lists the host's folders that no window has open. The reader is the connected
project with the lowest entity id when the host gets its first project or its
reader leaves or disconnects; it stays the reader while it is connected
(`ClaudeSessionStore::host_reader`). A host is read only once a connected
workspace has it (`start_host_read`); before 2026-10-19 projects not yet
connected read it too, and their results were dropped. The other projects on the host only ask
for their own folder's earlier sessions, which the host lists one folder at
a time through the reader's project (see "One list at a time" below).
Before this (2026-10-16) every project
read the whole host, and with 7 projects on devbox Zed started about 3 `ssh`
commands a second, 96% of them reading the same transcript ends 7 times.

* **Running sessions**: `claude agents --json` lists every session running on
  the host, in any folder. The status comes from the session's registry file
  when the pids agree, since `claude agents` reports a session whose turn is
  over but whose background command still runs as busy. The registry files
  are read at the same time; an interactive entry whose file wasn't read
  is left out until the next read, also when no file at all was read, as
  `claude agents` gives no entrypoint and a `claude -p` run, such as the
  message box's request for Claude's commands, also says "interactive" (a
  new tab once took such a run for its new session, 2026-10-17). Background
  entries count without their file. Claude's spare process (`"spare": true`)
  is left out, as on this machine. The host's shell can print lines before
  the list, such as one from its startup files, which can start with "["
  too, so each line that starts with "[" is tried until one parses as the
  list (`parses_running_sessions_of_a_host`). The registry script
  (`READ_REGISTRY_SH`, `read_registry_powershell` on Windows hosts) prints,
  after each registry file with a job id, a line `job<TAB><job id><TAB>`
  with the job file's `state`, `tempo`, `needs`, `detail` and `updatedAt`
  as one JSON object: a job file is a few KB, and the host is read every few
  seconds. One `awk` reads every registry file and job file (since
  2026-11-19; before, the script ran `tr`, `sed`, `grep` and `paste` for
  each session: 76 processes and 21 ms of CPU every 5 seconds for the 20
  sessions of a test host, 226 processes and 62 ms for 60), and a file that
  goes while the script runs is passed over. The `state` that `claude agents --json` prints stays when the
  registry file takes the entry's place, for a job whose line didn't come
  (`keeps_the_job_state_of_background_sessions_on_a_host`,
  `test_registry_script_prints_job_lines`; the Windows script is not run on
  a Windows host yet).
* **What running sessions are doing**: the last 64 KB of their transcripts.
  On a Unix host the last 1 MB is read there first and Claude's prompt
  snapshots and request records (`prompt_snapshot`, `api-request-blob`,
  `api-request-shape`, up to hundreds of KB each) are left out, so Claude's
  last reply is nearly always in the 64 KB (39 of 40 transcripts of a day
  on the devbox, 36 without leaving them out, 2026-10-17).
* **Earlier sessions**: Claude's ACP adapter on the host, through the
  connection the Agent Panel of the reader's project shares, for the folder, and on Unix
  hosts also for its removed worktrees. Sessions that belong to another
  folder or were started by `claude -p` are left out. Paseo's sessions also
  say `sdk-cli` (it runs Claude through the Agent SDK), so a session whose
  id is in one of the host's Paseo agent records (`~/.paseo/agents/*/*.json`)
  is kept (the user couldn't find a Paseo session in the sidebar,
  2026-11-04). The same script that
  reads their first entrypoint also prints, for a fork, the session its
  `forkedFrom` names (`fork <id> <original>`), and the id of each session's
  first message with when its transcript was made (`first <id> <message>
  <seconds>`, the file's birth time), so a fork that `--fork-session` made,
  which Claude Code 2.1.316 doesn't mark, goes with the oldest session of the
  same first message, as on this machine (`originals_by_first_message`; the
  adapter's list has only when each session was last used, which would take
  an original used after its fork as the fork; without a birth time it
  doesn't guess); a fork the sidebar of another Mac started is found the same way (`test_host_scripts_on_worktrees`,
  `test_originals_by_first_message`; the Windows script was run on the
  Windows PC's PowerShell 5.1 with test transcripts on 2026-11-03). When the adapter has exited, as after the SSH
  connection dropped, it is started once more. On a Unix host one `awk`
  reads the start of every transcript of the folder and its worktrees
  (`leave_out_script`, `SORT_TRANSCRIPTS_AWK`, since 2026-11-18), with one
  `stat` for when they were made, and only a session kept with one of the
  folder's worktrees that isn't left out gets programs of its own, a `tail`
  and a `grep` for its last folder; the script that finds the worktrees'
  folders reads the ends of their transcripts with one `awk` too
  (`worktree_folders_script`). Before, the scripts ran `head`, `grep`, `sed`
  and `stat` for each session, about 29 processes, each minute for every
  folder: one devbox folder has 884
  sessions, 719 of them `claude -p` runs kept with a worktree, and its list
  took 6.9 s, 12.4 s of CPU and 25784 processes, for each Mac connected to
  it, which a 180 s look at one connection confirmed (73.5 s of CPU, 70.2 s
  of it in short processes). Now it takes 0.2 s and about 80 processes
  (0.03 s for a folder with 73 sessions, 0.02 s for one with 78), and
  finding its 119 worktrees 0.03 s (0.25 s before); measured on the devbox
  with copies of the scripts (see [Tests](#tests)), with
  the same output but for one case: the start is read in whole lines until
  64 KB are read, so the id of a first message longer than that, as one
  with a pasted image, is found (3 of the 1035 sessions measured had none
  before, and a `--fork-session` fork of such a session wasn't told from
  it). The scripts set `LC_ALL=C`: in a UTF-8 locale GNU `grep` takes an end
  of a transcript that starts inside a character for a binary file and
  prints no folder. The Paseo records are read once, and a session counts
  as Paseo's when one of them has its id as a whole string. A host without
  `awk` fails the list, and the folder keeps the last one
  (`test_host_scripts_on_worktrees`,
  `test_host_scripts_start_no_program_for_each_session`; run on the devbox
  with gawk, mawk, BusyBox awk and the one true awk 20231127, and with
  dash, bash, BusyBox sh and zsh as `sh`; not run on a macOS host).
* **One list at a time**: a host lists the earlier sessions of one folder
  at a time, for the projects of every window, through the adapter of the
  reader's project (`list_folder`, `list_in_turn`, `FolderLists`, since
  2026-11-19). The adapter lists any folder it is asked for, as it always
  did for the folders no window has open, so the other projects start no
  adapter for the sidebar, and a host runs one for each Mac's Zed, not
  one for each project (48 to 54 MB each on the host). A project whose
  list is wanted or due waits for its host's turn; the 30 seconds an
  adapter has to answer count from when the list starts. When a list of
  the same folder started meanwhile, after this project came to want one
  or got its last one, as for the same project in a second window, the
  project takes that list (`test_a_host_lists_one_folder_at_a_time`). A
  list that fails leaves nothing to take and is tried again as before.
  Before, every project listed its own folder through an adapter of its
  own, as soon as the list was due:
  * Each adapter is a session on the one SSH connection Zed keeps to the
    host, like each project's server and each tab, and sshd refuses the
    sessions past its `MaxSessions`, after which `ssh` makes a connection
    of its own for every command (see the known gap about `MaxSessions`).
    A window held two sessions for each project and one for each tab: 37
    for the 15 projects and 7 tabs of the test host, 67 for two windows
    with the same projects, which then made 98 SSH connections a minute
    while idle (Zed's `ssh` processes took 5.35 s of CPU a minute, 0.81 s
    with one window, the host 10.2 s, 4.25 s with one). With 15 projects
    and 20 tabs that was 50, and 80 with all of them in two windows; now
    it is 36 and 51, one session for each project and each tab and one
    adapter.
  * All projects of a host connect again together, and each list then
    started its adapter again, all at once. Of the 17 times the MacBook
    connected its 9 devbox projects again while someone used it, in the
    day up to 2026-11-18, 121 adapters started and 50 lists didn't come in
    time; the folders showed their old lists meanwhile and, after three
    failures in a row, the warning that they may be out of date. Now one
    adapter starts and the folders are listed one after the other: on the
    test host, after its connection was cut for 7 seconds, the 15 folders
    of two windows were listed within about a second, 15 lists and not 30
    (before, with one window, 15 adapters started and 15 lists ran in the
    same second; that host has 64 idle cores and no list came late on it
    either way, so the lists that came late on the devbox are still to be
    counted there with the new build).
  * Two windows with the same projects listed each folder twice a minute.

  Measured on 2026-11-19 on the test host with 15 projects, 7 tabs and 20
  running sessions, idle (see [Tests](#tests)): one window holds 23
  sessions on the connection where it held 37, two windows 38 where they
  held 67 and no command made a connection of its own (15 a minute
  before); the host runs 1 adapter (87 MB) where it ran 15 or 30 (about
  50 MB each), and each folder is listed once a minute with two windows.

  When the reader's project leaves or disconnects, the next reader's
  adapter starts with the next list. No list starts while no connected
  project reads the host, which the store rules out for a project that is
  connected itself.
* **The adapter's files**: Zed's server on the host installs the adapter
  when a project asks for it, into
  `~/.local/share/zed/external_agents/registry/claude-acp/v_<version>_…`
  (461 MB for 0.108.0 on the devbox), in the version the agent registry
  named when that server last loaded it. Every project of every Mac has a
  server process of its own on the host, and all of them use this one
  folder, so they agree on it through file locks (since 2026-11-18,
  `crates/project/src/agent_server_store.rs`):
  * A server takes the folder's lock (`.lock`) before it looks whether its
    version is there, and keeps it while it downloads the version and
    removes old ones (`lock_installation_dir`). Of several servers that
    miss a version, as the projects of a Mac that connects again right
    after a release, one downloads it and the others wait and find it
    there.
  * A server holds a shared lock on the lock file of the version it handed
    out last (`v_<version>_….lock`, `VERSIONS_IN_USE`) until it hands out
    another version or ends. A version is removed, with its lock file, only
    when it is older than the one just handed out and no server holds it
    (`version_is_in_use`).
  * A server loads the registry again when a project asks for the adapter
    and the last load is more than an hour old, and answers once the load
    is in, with the version it brought (`handle_get_agent_server_command`,
    since 2026-11-19). It waits 5 s at most (`REGISTRY_REFRESH_WAIT`; the
    devbox loaded the registry in 0.2 to 0.5 s that day): after that it
    answers with the version from before, and tells Zed once the new one
    is in, which starts the adapter in that version at the next list, as
    for a project on this machine. For a day the request that found the
    registry stale was always answered with the version from before. The
    adapter then started in it and again in the new one within a minute,
    and a server that held no version yet downloaded the old one again
    when the other servers on the host had removed it (461 MB for
    0.108.0), which then stayed until the release after the next, as its
    folder was newer than the new version's. A server holds no version
    while its project wasn't asked for its sessions, as one started while
    nobody used the Mac (see "Timing" below). Found by reading the code on
    2026-11-19, not seen on the devbox. The same came to a server within
    the hour after it started, as every server loads the registry when it
    starts: one started 20 minutes before a release, and first asked for
    the adapter 20 minutes after it, answered with the version from
    before. A server's first answer for an agent therefore waits for a
    load of the registry however new the last one is
    (`registry_agents_asked_for`, since 2026-11-19, one more load for each
    server); from then on the server holds a version, which nobody
    removes, and the hour applies
    (`test_get_agent_server_command_refreshes_the_registry_for_a_first_request`).

  Before, a server installed its version whenever the folder wasn't there
  and then removed every older version folder, and it loaded the registry
  only when it started. On 2026-11-18 seven servers on the devbox that had
  started before release 0.108.0 wanted 0.107.2 and those started after it
  0.108.0: each group removed the other's version and downloaded its own
  again, the servers of a group all at once, and a download that finished
  second first removed the folder the first had put there. The MacBook's
  log of that day has 129 downloads of the adapter, 11 that failed in the
  rename ("Directory not empty"), 25 starts of an adapter whose file was
  gone ("no such file or directory", exit code 127) and 141 lists that
  didn't come in time, 108 of them within two minutes of a download; the
  devbox's server logs have 503 downloads of 9 versions over the weeks
  before, each server with the one version of the day it started
  (`registry_archive_installs_once_for_several_servers`,
  `test_remove_stale_versioned_archive_cache_dirs_keeps_versions_in_use`,
  `test_get_agent_server_command_refreshes_a_stale_registry` in
  `crates/project`; not yet seen on the devbox with both Macs on the new
  build, see the known gaps).
* **Timing**: the reader's project has Zed's server on the host watch
  `~/.claude/sessions` and `~/.claude/projects` (added as hidden folders of
  the project), so changes show within about a second: a registry change
  reads which sessions run, a transcript change reads that transcript's end.
  Zed's server tells of a change 100 ms after it (`FS_WATCH_LATENCY`); a
  registry change is then read 20 ms later (`STATUS_DEBOUNCE`), other
  changes 100 ms later (`DEBOUNCE`), together with what came meanwhile.
  While only transcripts change, their ends are read at most every 500 ms
  (`TRANSCRIPT_INTERVAL`, since 2026-11-13): a working Claude adds to its
  transcript with every tool call, each read is a command on the host and a
  rebuild of every window's list, and four transcripts growing ten times a
  second were read 63 times in 10 s before and 21 times after
  (`churn.py`). A change of a status or of the marks ends that wait, and
  its read takes the changed transcripts along, so what a row says Claude
  is doing can be half a second behind, and its status is not. The
  read of which sessions run starts `claude agents --json` and the registry
  script at the same time, and the registry files, which hold the statuses,
  come first (45 ms and 135 ms on the devbox on 2026-11-12): with the list
  of the read before, their statuses go into the store at once
  (`read_running`, `ClaudeSessionStore::set_host_statuses`), but only while
  they name the very sessions the host's list has, read since a project
  connected, as a session that started or ended shows with the new list
  (`early_statuses_need_the_sessions_the_host_lists`), and while every
  background session of that list still has the registry file of its
  process (`parse_early_statuses`,
  `early_statuses_need_the_registry_files_of_the_listed_processes`): one
  without it is ending or starting again, and its entry in the list of
  before says "busy" while a command of its ended turn runs, so a session
  being stopped could show as working until the new list came (found in
  review on 2026-11-13). They wait for the list also when a background
  session has no line of its job file, as how its turn ended then comes
  from the list alone, and the earlier list's "working" would count a
  turn that failed as finished. So a status change
  shows on its row about 150 ms after Claude wrote it, plus the
  connection's round trip (about 310 ms before 2026-11-12; measured on a
  test instance whose sshd allows 64 sessions per connection like the
  devbox's, see [Tests](#tests)).
  Nothing watches the job files, which Claude Code writes within
  milliseconds of the registry file, before or after it: a read for a
  status change that finds an idle session whose job file still tells of
  a running turn is followed by one more 250 ms later (`JOB_FILE_FOLLOWS`
  in `remote.rs`, `waits_for_job_file`; since 2026-11-13, as the read now
  comes 20 ms after the change, not 100 ms, and how such a turn ended
  would wait for the next read, up to 5 seconds). That read doesn't wait
  for the 500 ms between reads of transcripts, and it is the reader's:
  a workspace that stops being the reader drops it (left behind, it woke
  that workspace's loop every 100 ms). No test drives the
  reader's loop, so this is covered by reading only.
  Setting up that watch fails on a host where Claude has not made those
  folders yet, and is tried again 60 seconds after the last try ended; a
  try gives up after 60 seconds, as a server that doesn't answer would hold
  up the reads too.
  Each turn the reader
  checks that both hidden folders are still in its project, since the server
  can drop one without any event; a dropped one is logged and added again.
  Each read is logged at debug level as "claude sidebar reads <what> on
  <host>", `what` one of `running list`, `transcript ends of <n>`,
  `history`, `closed folders`, `folder check` and `watch`
  (`log_host_read`), which the scripted scenarios count.
  Whatever else happens, the reader reads which sessions run 5 seconds after
  the host's last successful read (3 seconds, with every transcript end,
  without the watch). Another project on the host reads it only when the last
  successful read is 15 seconds old (`RUNNING_TAKEOVER`), as when the
  reader is stuck, and only one read of a host runs at a time: the read
  belongs to the project that started it (`start_host_read` and
  `finish_host_read` take the project), the reader may start one only 2
  minutes after another project's read started (reading the login
  environment and running the command each have 60 seconds; the start is
  the time right before the read, after a watch try that can take a
  minute), another project that reads because the reader didn't takes
  over a read that started more than 15 seconds ago (before 2026-10-18 it
  waited for the reader's read like the reader does for others, so a reader whose server stopped answering
  held the read and every row of the host stayed stale for about 50
  seconds), and a project that leaves its window ends its read. The earlier sessions are listed apart
  from these reads, so a slow list doesn't hold them up: every 60 seconds,
  when the set of sessions running in the folder changes, or when a running
  session that the list doesn't have yet gets a new last prompt, and only
  while someone used this Mac in the last minute (`history_list_wait`,
  `user_is_present`, since 2026-11-18): a list that is due while nobody
  does waits, the loop looks again every 3 seconds, and the list starts
  within those once someone is back. The list is for someone who looks at
  the sidebar, and a Mac that wakes for maintenance with its lid closed
  connects again too: in the day up to 2026-11-18 the MacBook connected its
  9 devbox projects again 85 times, 4 or 5 times an hour all night, 75 of
  them with no action in the sidebar within 2 minutes; each time all 9
  folders were listed at once, each list started Claude's adapter again,
  as it exits with the connection, and those 75 times had 374 of the day's
  443 adapter starts and 99 of its 141 lists that didn't come in time.
  Which sessions run and what they do is read as before, also while nobody
  is there, as the pop-ups and sounds come from it. On Linux, and in
  tests, someone always counts as there (`test_history_list_wait`; the
  loop itself has no test, and this was not run on a Mac). A `zed claude`
  command counts for a minute like someone at the Mac (`note_command`,
  `lists_have_a_reader`, since 2026-11-19, `test_lists_have_a_reader`): a
  script that drives this Zed over ssh is no input at the Mac, so on a Mac
  nobody sat at, `zed claude ls` left out a session that started and ended
  since the lists stopped, and `zed claude open` didn't find it. The
  command that comes first still sees the lists of before, as they start
  with it. Two more things wait for someone on such a Mac, or for a
  command: a tab from last time whose session isn't in the lists stays
  among the saved tabs until its folder is listed, and after Zed starts
  while nobody is there, as when the installer starts it again on a Mac
  left alone, the SSH folders show the lists saved before. Failed lists
  retry after 10 seconds, doubling up to 5 minutes. Reading the host's login
  environment and running a command each give up after 60 seconds; the ACP
  adapter's list gives up after 30 seconds.
* **What a read counts as**: a read of the running sessions succeeds only
  when both `claude agents --json` and the registry files were read (the
  statuses that go into the store ahead of the list count as the same read). The
  store keeps, per host, the newest successful read by the time it started; a
  read that started earlier and ended later changes nothing, and a session's
  status that changed later than the read saw stays. The same list read again
  changes nothing but its time.
* **Errors** show as a warning icon on the folder's header: when the running
  sessions were never listed since the project connected (for example
  `claude` is not on the PATH; this one goes once the host was read, by
  this project or another one on the host, `has_read_host`), when the
  earlier sessions were never listed,
  or after 3 failed lists of the earlier sessions in a row. The two errors
  are kept apart (`running_error`, `history_error`; the running one shows
  when both are there), so a list of one kind that works doesn't hide the
  other's failure, and "since the project connected" starts again each
  time the connection drops; the earlier sessions are listed again as soon
  as it is back and someone uses this Mac (see Timing). A project that
  just opened has no agent panel for a moment; the list waits for it (tried
  again every second) without a warning.
* **Cache**: every listed SSH folder is saved with its connection options
  (without a password) in `claude_sidebar_remote.json`. While no project in
  any window reads the folder, its rows come from this cache. A project whose
  connection dropped still counts as reading until it leaves its window, and
  keeps what it read last. A cached session that runs shows its status while
  a project in this window is connected to its host, since the host's list
  has every session running there. The host's reader also lists that host's
  other cached folders every 60 seconds or when the host's running sessions
  change, while someone uses this Mac, like its own folder's (see Timing).

### Merging

The store merges the local lists, every SSH folder's list and the cached
folders. Which sessions run on an SSH host, their statuses, the ends of their
transcripts and the creation times of their transcripts come from the host's
one list (see "What a read counts as"), for every project on the host. When
two windows read the same folder, a row the host listed wins over a row for a
running session that one window's list doesn't have yet. A session running in
an SSH folder that no window reads shows under that folder. When the last
project on a host leaves its window, the host's list goes with it, and a
read that ends after that, such as the one before stopping a session of a
project you closed, doesn't bring it back (`set_host_running` keeps only the
lists of hosts the store still has); while a project on it is only
disconnected, the list stays as it was read. The sessions running on each
host whose list is read are noted in `claude_sidebar_remote.json`
(`remember_running_hosts`, `RemoteCache::remember_running`), and a host not
read, as after Zed starts with none of its projects open (Zed brings back
the project in front of each window only), shows those as the sessions that
run there, with its machine's title as not connected, until its list comes
(`ran_last`, since 2026-11-16, `test_a_host_not_read_shows_what_ran_there_last`).
Before, they counted as stopped, so the host's machine left the list, and
on 2026-11-16 a session that worked on the devbox could be found only by
showing every session. They are noted in the order of their rows, the one
they started in, and keep it while the host isn't read (`ran_place`, since
2026-11-19): with no start to go by they came newest first until then, and
the rows turned around when the host's list came, 0.07 to 0.1 s after they
showed on a test instance whose host is the instance itself (4 of 4
recordings on 2026-11-18) and as long as the host takes elsewhere. A file
from before has them by their ids, until the host is next read. The host's
marks are not kept on this Mac, see the known gaps.

## How a row finds its tab

This is the part where most past bugs were. When you click a row, the sidebar
has to decide whether a tab already shows the session, and which one. It uses
these methods:

| Method | Used for | Code |
|---|---|---|
| The terminal in this window whose foreground process has the session's pid | Local interactive sessions, wherever the tab came from | `open_session`, `focus_terminal` |
| The link made when the sidebar opened the tab with `open <id>`, once the tab is there, or for a tab whose command is typed into a shell (a preview's, pi's or a terminal's on this machine) once it is typed. A preview's tab has it sooner, once its shell is ready and before it waits for Zed to draw it (since 2026-11-18, see "A preview or a session tab … that opens behind another tab" in the click table); when its open fails after that, the link is taken back ("its open failed"). | Sessions opened from a row, the preview, tabs reopened after a restart | `start_in_terminal` |
| The job the tab's attach script names in its title once `claude --bg` started it (`claude <job id>`, `attach_title_job`, caught as the terminal reports the title, `watch_attach_title`, `start_jobs`): the running session of that job on the tab's host, whatever its folder, whenever it started and whichever other sessions start meanwhile, here or on another Mac. Without a job, as for the `claude` the script runs in the tab of a folder Claude doesn't trust yet, the first session that shows up in the folder after the click (for the fork of a session kept with a worktree on an SSH host: in the worktree, or else in the project's folder, since 2026-11-19, as the script starts it in the project's folder when the worktree is gone, which the sidebar doesn't ask the host about, `test_a_fork_from_a_removed_worktree_links_in_the_projects_folder`; a new session in the worktree itself is taken before an earlier one in the project's folder, and on this machine, where the sidebar looks the folder up before the tab, only that folder counts, `can_start_in`, `test_a_fork_in_its_worktree_leaves_a_new_session_of_the_projects_folder`: for some hours of that day the earliest new session of both folders was taken on every machine, so such a tab could take a session started in the project's folder in the same seconds, as from another Mac, which then read as the fork; allowing 2 minutes of clock difference with the host), that was not running before, that no window's sidebar links or opens and whose job no tab named; a background one only once the tab waited `JOB_TITLE_WAIT` (10 s) for its title, which Zed can lose when it comes together with Claude's own (checked again every 2 seconds). The tab waits up to 15 minutes while its task runs, as a new folder's trust check comes before Claude registers. Before 2026-10-23 every new session linked by folder and time, and a second start in the folder waited until the first linked. The tab of a click that takes a session started ahead gets that session's job from the sidebar at once (`take_ready`, `taken_ready_jobs`, since 2026-11-16), as its title never names the job when `ready.sh` started the keeper too: the keeper's snapshot carries Claude's title by the time the tab connects. Without a job a tab never links a session started ahead that no click took yet. Before 2026-11-16 such a tab stayed without a link for 10 s, its row looked as without a tab, a click on the row opened a second tab of the session, and the first tab then linked the next session started ahead in the folder. | New sessions and forks | `link_new_sessions`, `PendingStart`, `test_new_sessions_in_a_folder_link_by_their_jobs`, `test_a_new_session_without_its_job_title_links_later`, `test_the_tab_of_a_session_started_ahead_is_its_own_at_once` |
| Moving a link to the new session id of the same runner: the same background job, or the same interactive `claude` (pid and start time) | Every kind after `/clear` and `/resume` | `follow_cleared_sessions`, `session_runners` |
| A terminal of an SSH project in this window that Claude titled after the session, when no other session running on that host has that name; the click then links it | A `claude` you typed into a terminal of an SSH project | `remote_tab_showing`, `session_shown_by_title` |
| The tmux pane in the registry file, which makes the session attachable; a second click then uses the link of the tab it opened | Interactive sessions in tmux, on SSH hosts and here | `open_session` (`attachable`), `attach.sh` (`running`, state `other`) |

On every click, before looking for the tab, the sidebar drops links that no
longer hold (`open_session`, the `retain` over `session_terminals`). The
link of a tab that is still opening (`opening`) always stays: a preview's
tab is linked while it waits to be drawn, with no program in its shell yet.

* **SSH session listed as running**: the link stays while the tab's task (the
  `ssh` command) runs, or for a tab where you typed `claude`, while the tab
  is open, unless its title tells that it shows something else
  (`title_shows_other`): Claude's list of sessions ("claude agents"), or the
  name of another session running on that host. Claude titles a terminal
  "✳ Claude Code" until the session has its AI title, an interactive
  session's registry name is made from its folder, and a session started
  with a prompt is named after it, so a title that names nothing known keeps
  the link. The names (`session_names`) are the registry name, the session's
  title and its transcript's title.
* **SSH session not listed as running**: the link stays only while the tab's
  task runs and its title still tells it starts its session
  (`starts_session`), here the attach script's `claude`, which it sets
  at its start and Claude replaces once it runs: Claude has not registered
  on the host yet,
  as when it starts slowly after the host restarted, or the host couldn't
  be read. Other sessions running in the folder don't matter (before
  2026-10-18 one of them dropped the link, and a second click opened a
  second tab for a session that was still starting;
  `test_a_remembered_tab_is_focused_while_it_shows_the_session`). That
  is the question for Claude's tab, whose task goes on to Claude's list
  of sessions or to another session. The task of a pi session's tab or
  of a terminal's ends with the session, so such a tab keeps its link
  for as long as its task runs and it shows no note and doesn't watch
  (`agent_driver::tab_shows_unlisted_session`), also once pi or the
  shell gave it a title of its own. On 2026-11-19, with the attach
  script as the task of a tab of this machine, every tab with a task was
  asked for its start script's title: the tab of a new pi session or
  terminal that the host didn't list yet, as when its read of the other
  agents took longer than the 10 seconds a new tab's link is kept
  anyway, lost its link at a click on any row, was labelled `claude`,
  and its row then opened a second tab. A pi session listed among the
  folder's earlier ones was asked that way before that day, as while its
  running file wasn't read
  (`test_a_pi_or_terminal_tab_keeps_its_link_while_the_host_doesnt_list_it`).
* **A tab whose connection dropped**: the link stays while the tab waits to
  start its `ssh` again, while it starts it, and for 30 seconds after
  (`RESPAWNED_KEEPS_LINK`), whatever the host's list says, as its attach
  script tells whether the session runs, starts again or was stopped (see
  "SSH connection drops"). Right after the host's reboot its list shows
  every session as not running until the tabs start them, and by then
  Claude had titled such a tab after its session, so until 2026-11-08 a
  click dropped these links, and the tabs then ended as tabs of no session
  (`test_a_waiting_tab_keeps_its_session_while_the_host_lists_it_as_stopped`).
* **Local session**: the tab the sidebar opened for a Claude session runs
  the attach script as its task since 2026-11-19, and keeps its link by
  the two rules above for an SSH session: while the task runs, unless its
  title tells that it shows something else, and for a session not listed
  as running only while the title still tells that the script starts it
  (`test_a_tab_of_this_machine_runs_the_attach_script_as_its_program`).
  For a tab without a task, as a preview's, the link stays while the
  tab's foreground program is
  `claude`, `zsh` (a preview), a tmux client (`tmux`, `tmux: client` on
  Linux), or `sh` while the tab has the attach script's title `claude`, as
  a local tab behind others ran the attach script until you switched to it
  (before 2026-10-18 such a tab lost its link, wasn't saved and wasn't
  titled after its session), and no other running session uses that
  process; a preview of a
  session that runs now loses its link and closes (see the click table).
  The tab's shell itself doesn't count as its foreground program (`foreground_command`
  compares with `Terminal::shell_pid`). On macOS the terminal's own process
  is `/usr/bin/login`, which starts the shell as its child, so the shell is
  the child of `login` that the process in the foreground is or comes
  from, and the terminal's own process elsewhere (`choose_shell_pid`,
  `the_shell_is_the_child_or_the_one_login_started` in
  `crates/terminal/src/pty_info.rs`). The terminal looks at its processes
  when it has new output, so on macOS the shell is known with the shell's
  first output at the earliest; until then `Terminal::shell_pid` is
  `login`'s process, and `Terminal::shell_runs_program`, which the box asks
  whether the tab's script ran, says no (`runs_program`,
  `the_shell_is_no_program_it_started`). Until 2026-11-19 only a
  foreground process that was `login`'s child itself told the shell, and
  one that looked while a program of the shell ran learned nothing for as
  long as it ran (before 2026-10-18 the sidebar
  and the box never saw the shell on a Mac, and a local tab back at its
  shell looked like a preview; Linux was right already).
  After `/exit` in `claude attach`, Claude runs its list of sessions as its
  own binary by its path (`…/claude/versions/<version> agents`), and stays
  in that process when you go back to the conversation; Zed gives no
  program name for a path, so the sidebar counts that path as `claude`
  (`foreground_command` with `Terminal::foreground_process_program`,
  `is_claude_binary`). Before 2026-10-18 such a tab lost its title (Zed
  showed "alpha — sh agents") and its link, and closing it stopped nothing
  (`test_claude_binary_by_its_path`). A local background tab whose title Claude sets to its list of sessions ("claude agents") or to another session, as after /exit and a pick in that list, loses its link at the next click on a row, as an SSH tab does (`tab_shows_other`), and closing it then stops nothing; back in its own session it keeps its title.
* A dropped tab that still runs, such as one showing Claude's list, gets the
  label `claude`, so it no longer carries the session's title. A tab of an
  SSH session whose attach script ended with an error stays to show why, as
  a dead tab (`dead_tabs`), and closes when its session opens in a new tab;
  so does a tab of a Claude session of this machine since 2026-11-19.

Every link the sidebar makes or drops is logged at debug level: "claude
sidebar links <session> to terminal <id> by <how>", with `how` one of
`link_new_sessions`, `follow_cleared_sessions from <old id>`,
`remote_tab_showing`, `start_in_terminal` or the relink after a stop that
didn't happen, and "claude sidebar drops the link of <session> to terminal
<id>: <why>" (`log_link`, `log_unlink`). The scripted scenarios read them
(`Slot.links` in `~/e2e-sb/scenarios/e2e.py`), and so does a report from a
Mac's Zed.log.

Other uses of the links: the tab label follows the session title
(`follow_session_titles`; the task label of an SSH tab and, since
2026-11-19, of a Claude session's tab on this machine, and the title
override of a local tab without a task that the sidebar opened, as a
preview's, while it shows the session, checked again
whenever Zed reports a new program in the tab, and every quarter second for
up to 10 seconds after the sidebar typed its command (`title_once_started`),
as Zed reports a program by its name, which stays `zsh` for a preview and
`sh` once the attach script runs `exec claude`; a terminal where you typed
`claude`, here or on an SSH host, keeps the title Zed gave it); "you are looking at this session" for
pop-ups (`is_looking_at`); the highlighted row following the tab you switch
to and the file each session remembers (`viewed_session`,
`follow_viewed_session`; the row you clicked stays the highlighted one
while its tab is still opening, and until 2026-11-18 it also did for the
10 seconds its id stays in `opening` once the tab opened, so a switch to
another session's tab in the terminal panel right after a click left the
clicked row highlighted,
`test_the_opened_row_follows_a_tab_switch_right_after_a_click`; while the
tab in front is one of a new session or a fork whose session hasn't shown
up as running, so that it has no row yet, no row is the highlighted one,
since 2026-11-19 (`new_tab_in_front`, by `pending_starts`): until then the
session whose tab was in front before stayed drawn as the opened one until
the new row came, 0.4 s after a click on "+" with no session started ahead
in a recording on a test instance, and the row itself still comes then; a
row you click while the new tab waits stays the highlighted one while its
own tab opens, as one whose project opens first, by the same rule as
above, where for some hours of 2026-11-19 it spun without the highlight,
`test_no_row_is_the_opened_one_while_a_new_tab_waits_for_its_row`); stopping a session when its tab closes
(`stop_when_closed`); the close prompts (`busy_remote_sessions`); and the tabs
saved at quit (`shown_sessions`). The pop-up check, the highlighted row and
the close prompts also count a tab of an SSH project that Claude titled after
the session, and a terminal tab dragged into the center when it has the
focus. The pop-up check counts the links of every window's sidebar, as the
window you look at can be another one.

## Kinds of sessions

The behavior tables use these kinds. A session changes kind over its life, for
example a session on an SSH host that is not running becomes a background
session with a tab when you click it (a local one becomes a preview first).

| Kind | How it comes about |
|---|---|
| Not running | Any ended session. Rows show it as a plain one-line row. |
| Plain, kept by `zed-term` | Started, forked or opened from the sidebar where it has `zed-term`, since 2026-11-26 ([Plain sessions](#plain-sessions)). In the tables below it goes where a background session goes, with its keeper in place of Claude Code's commands; where it differs, that section says how. |
| Background, with a linked tab | Opened, started or forked from the sidebar before 2026-11-26, or on a machine without `zed-term`. |
| Background, with no tab in this window | Started from another window or Mac, a tab closed while Claude was busy, Ctrl+Z in the tab, or the sidebar lost its links (a restart without the saved tabs). |
| Interactive, in a tab the sidebar opened | The fallbacks of the attach scripts and the preview: the folder is not trusted yet (`claude --bg` refuses, so Claude runs in the tab where it can ask), or the job id the session would get is taken by another job after `/clear`, so it resumes under its own id in the tab; since stopped jobs stay (2026-10-23), also when that other job is stopped, as for a conversation from before a `/clear` in a job the sidebar stopped. |
| Interactive, in a terminal the sidebar did not open | You typed `claude` in a terminal: a Zed tab, Terminal.app, or an `ssh` session. |
| Interactive, in tmux | You typed `claude` in a tmux pane, on an SSH host or here. |
| Preview | A local session that is not running, after you click it. |
| Terminal | A shell started with "New Terminal" in a project's right-click menu ([Terminals](#terminals)): on an SSH host kept by `zed-term` (before 2026-11-06 in a tmux server of its own with tmux 3.4), like a background session; on this machine too since 2026-11-06 when Zed carries `zed-term` for it (Linux, Apple silicon Macs), elsewhere the tab's own shell. It shows only while its shell runs. |

## Plain sessions

Since 2026-11-26 a Claude session the sidebar starts is a plain `claude`,
kept by the sidebar's own `zed-term`, wherever the sidebar has `zed-term`
(Linux hosts, this machine on Linux and on an Apple silicon Mac). Until
then every session it started was a background session of Claude Code
(`claude --bg`, shown with `claude attach`), which is all that kept a
session running without a tab when the sidebar began. The owner asked for
the change on 2026-11-25:

* Claude Code's Code Mode doesn't work in a background session (2.1.332
  says so at the session's top, and the check is in its program), and the
  owner starts every session from the sidebar.
* A background session edits a git repository's files only in a worktree of
  its own unless the repository's settings say otherwise, and Claude Code
  ends one that had no terminal and no input for an hour.

Everything the sidebar did for a background session it does for a plain one;
the plan and the two rounds of review it went through are in
`~/Dev/zed-reports/plain-sessions-20261125` on the devbox. The sections
above describe background sessions, which the sidebar still shows, stops and
starts as before: the ones started before the change, until they end, and
every session on a machine without `zed-term` (a Windows host, an Intel Mac,
a host the upload failed on).

### What Claude Code does, as measured

With Claude Code 2.1.332 on the devbox, in a configuration of its own
against a stand-in for the model (2026-11-25):

* `claude --session-id <uuid>` starts a session with that id, and `claude
  --resume <id> --fork-session --session-id <uuid>` a copy with it. `claude
  --bg` ignores `--session-id` ("--bg manages the session id").
* A plain Claude's registry file says `"kind":"interactive"` with the status
  as a background one's, and `claude agents --json` lists it. `/clear` keeps
  the process and puts a new session id in the file. It has no job file.
* It ends within a second on SIGTERM (exit code 143) and on SIGHUP (129),
  and removes its registry file; `/exit` ends it with 0.
* `--resume` brings back the model chosen with `/model`. With
  `--allow-dangerously-skip-permissions` it brings back the permission mode
  the session ended in, but not the one that skips permissions, which
  `--dangerously-skip-permissions` or `--permission-mode bypassPermissions`
  gives.
* Ctrl+Z in a plain Claude without a shell above it prints "Claude Code is
  suspended. Run `fg` to bring it back." and takes no input until SIGCONT;
  the process is not stopped.
* Hooks given with `--settings '<JSON>'` run for that session only. A Stop
  hook's input has `session_id`, `prompt_id`, `permission_mode` and
  `last_assistant_message`; a hook has the session's environment.
* `claude rm <job>` removes `~/.claude/jobs/<job>` whole, with the `tmp`
  folder the session's files are in.

### How it is kept

* **The keeper.** `zed-term keep ... --kind claude-plain` runs `sh
  <launcher> <mode> <arguments>` (`launch.sh`, which ends as `claude`, so
  the pid the keeper started is Claude's). Tabs connect to it as to any
  kept program: one shows the session, the others watch until Enter, a
  click takes it. Its name is `claude-<a uuid of its own>`, which has
  nothing to do with the session's id: `/clear` moves a process on to
  another session, and a name made from the first one sent a click on that
  first session to the process that had left it (found in review).
* **The state file** `~/.cache/zed-term/claude/<name>`, which the keeper
  writes (`key=value` lines): the session its Claude shows now, read from
  Claude's registry file every second, its status and since when, how many
  tabs are connected, Claude's pid and the keeper's, the folder, the
  keeper's program and the launcher, how the session was started, and the
  boot it was started in (`/proc/sys/kernel/random/boot_id`, on a Mac
  `kern.bootsessionuuid`). It is in a folder of its own: the terminals'
  reader removes the records in `kept/` whose pid is gone, also Claude's and
  also in older versions of Zed, so nothing left there tells what went down
  with a host. Beside it `<name>.env` holds the environment the session
  first started with (`launch.sh`), which a start by the keeper or by the
  boot script uses, as they have none of a tab's.
* **Which process is Claude.** The registry file of the keeper's program,
  or of the newest process below it: Claude starts itself again as a child
  of its process when you turn on Code Mode in its first dialog, and that
  child writes the registry file (seen with the real model on 2026-11-26;
  the keeper followed a file that never came, and the state stayed at
  `starting`). The state file's `pid=` is that process, and the sidebar
  takes a session for a kept one when a state file names its pid and the
  file's keeper is above it, up to four levels (`mark_kept`, the registry
  script, `kept_by_keeper` in `attach.sh`): a state file stays when its
  host goes down, and another process can have the pid after the boot.
* **When the state file goes.** A keeper that stops its Claude (a Stop,
  the limit of one started ahead, seven days without a tab) writes
  `stopping` into it before any signal and removes it once Claude is gone,
  before it answers: a tab that opens the session meanwhile waits for
  that, 5 seconds at most, and then starts it, as the Claude that is
  ending and a new one would both have the conversation; `stopping` is
  never brought back. The keeper also removes the file when Claude ended
  with code 0. When Claude ended
  with 143 or 129 that the keeper didn't cause, the file says `ended`, with
  the status from before in `last=`, and goes 10 seconds later if the
  keeper still runs then: a host that shuts down ends the keeper within
  those seconds, and the file stays. An end with an error says `ended`
  without `last`. The keeper does nothing on SIGTERM but end. So a state
  file whose keeper is gone tells what happened: started in an earlier
  boot, written within the last 7 days, and not ended by an error, the
  session went down with its host and can be brought back (the files of
  dead keepers that name a session go when a keeper starts for it or a
  Stop ends it, so one that ran under another keeper since doesn't come
  back); otherwise it is
  stale, and `zed-term` removes it once it is 15 minutes old (the scripts
  only read these files: a keeper that a shutdown ended a moment ago has
  the boot of now, and its file is what brings the session back).
* **Opening a session** is `zed-term claude <mode> <session id> ...`
  (`crates/zed_term/src/claude.rs`), which the tab's script runs in place of
  itself. It takes a lock on the session's id
  (`~/.cache/zed-term/claude/<session id>.lock`), so two Macs that open the
  same session at once start one Claude. Then: a keeper that runs the
  session takes the tab (the keeper checks the session against Claude's
  registry file as the tab connects, and answers "moved" when its Claude
  went on to another conversation since the state file was written); else
  a session that went down with its host starts again under its keeper's
  name; else the tab asks every keeper that runs, as a state file can be
  a second behind its Claude after `/clear`, and waits up to 2 seconds
  while a registry file just changed; else `new`, `fork` and `open` start
  a keeper, `again` says "This
  session stopped while the connection was away. Open it again from the
  sidebar.", and `back` and `reopen` end, which closes the tab. What each
  tab decided is a line in `~/.cache/zed-term/log/claude.log`.
* **Stopping** is `zed-term stop <name> --session <id>`: the keeper stops
  its Claude only while it still shows that session ("moved" otherwise),
  and decides a stop and a tab that connects one after the other. For a tab
  that closed while the session was idle, `--idle --tabs <the tabs this Zed
  linked to the session>` (`SharedState::keeper_tabs`, noted as each tab
  is linked): "busy" unless the registry file says idle at that moment,
  "shown" when a tab is connected that is none of those, as one of another
  Mac, or one another window of this Zed opened after the sidebar looked
  whether a window shows the session; the tab that just closed, whose
  connection takes a moment to go, is one of them
  (`remote::STOP_KEPT_CLAUDE`, the same on this machine). A stop on an
  SSH host gives up after 30 seconds, as a job's does. On this machine the
  Stop button counts the session as stopped only when the keeper stopped
  it or it was gone: after "moved" its tab opens again for the
  conversation the keeper went on to, as for a job.
* **Ctrl+Z** typed into the tab ends `zed-term attach` with 0 and never
  reaches Claude: the tab closes and the session runs on, as Ctrl+Z in a
  background session's tab does. The box never sends it.
* **A crash.** When a signal ends Claude that the keeper didn't send, as the
  system's when memory runs out (or its process ends with the code of
  one, as the parent of a Claude that ran as its child does: 137 after
  SIGKILL, measured), the keeper starts it again on the same
  terminal, with the tabs still connected, and with the message of a host
  that went down when it was working; a second crash within a minute ends
  it. Claude Code's daemon does this for a background session.
* **Seven days without a tab** end a plain Claude only when it has been
  idle for seven days too.

### The launcher

`launch.sh` goes to `~/.cache/zed-claude/bin/launch.sh` on each machine
(`attach.sh` and `ready.sh` copy it there from the sidebar's files when it
differs), a place nothing cleans up, as a session that runs for weeks is
started again from it. A start by the keeper or by the boot script takes
the environment the tab that last started the session saved
(`<name>.env`), and its own on top: a credential that changed since is the
one of now. The hooks' command names `zed-term` by its path, escaped for
the shell and for JSON. It starts `claude --dangerously-skip-permissions
--session-id <id>` for a new session, `--resume <source> --fork-session
--session-id <id>` for a copy, and `--resume <id>` for one that ran before,
with the permission mode it ended in: Claude Code writes the mode into the
transcript as it ends, after the last message, which also tells one chosen
with Shift+Tab after the last turn (a Shift+Tab alone writes nothing; found
end to end on 2026-11-26, where a session stopped in plan mode came back
skipping permissions); for a Claude that was killed, the mode the turn hook
noted, else the last one the transcript names. A session without a transcript, as one that
got no message, starts with `--session-id` again, or as the copy it was.
`--continue` gives Claude a first message that says its work was cut off
(the text of `~/.config/zed-claude/reboot-prompt`, else an English
sentence), not before the machine has been up for a minute. Every start
passes the hooks below with `--settings`.

**The session's folder for temporary files.** A background session has
one in its job's folder: Claude Code names `$CLAUDE_JOB_DIR/tmp` in the
session's prompt, the owner's rules and skills put scripts, test folders
and worktrees there, and it is still there after the machine restarted,
where `/tmp` is empty then and every session's. The launcher gives a plain
session the same (2026-11-26): `~/.cache/zed-claude/jobs/<session id>/tmp`,
or the job's folder for a session that was a background job
(`~/.claude/jobs/<job>`, found by the session id in its `state.json`),
named with `--append-system-prompt`. Claude's own process must not have
`CLAUDE_JOB_DIR`: Claude Code takes it for a background session's in many
places. A `SessionStart` hook writes `export CLAUDE_JOB_DIR=...` into the
file `$CLAUDE_ENV_FILE` names, which Claude Code reads ahead of each shell
command, so the variable is there for those alone (checked with 2.1.332:
at a start, after `/clear` and after `--resume`; a `claude -p` started
from such a shell command runs as before). Nothing removes these folders.

### How a turn ended

Claude Code judges how a turn ended only for a background session: text
rules on the end of its last message and, where they don't decide, a small
model, whose word goes into the job file (`state`, `tempo`, `needs`,
`detail`). The sidebar's marks "waits for your reply" and "failed", the
Submarine sound and the line under a card come from that file. A plain
Claude has no such file, so the launcher gives it three hooks that run
`zed-term turn <event>` (`crates/zed_term/src/turn.rs`), which writes
`~/.cache/zed-claude/turns/<session id>`: one JSON object with a job file's
fields and the permission mode.

* UserPromptSubmit writes `working` with the `tempo` "active", Stop `done`
  with "idle", and StopFailure `failed` with the error as the `detail`. A
  hook returns within milliseconds and writes before Claude says that it
  is idle.
* The host's registry script and this machine's scan read the file into
  `LiveSession::job`, so `turn_end`, the "failed" mark, the sounds and the
  cards work as for a job file. The folder is watched on a host.
* **No "waits for your reply" for a turn that ends in text.** A plain
  Claude's turn that ends with a message is finished, whatever the message
  asks: telling a question from a result takes a model, as nothing Claude
  Code records says it. From 2026-11-26 05:55 to the next build of that day
  the Stop hook had a small model read the end of the last message
  (`zed-term judge`, `claude -p --bare --model haiku` with a prompt of the
  sidebar's own), as Claude Code does for a background session. The owner
  had it removed on the same morning. On 59 turn ends of the devbox's own sessions that prompt had
  called 11 of the 12 blocked that Claude Code called blocked, and 7 of the
  47 it called done, all of which left something for the owner to do; a
  rule on question marks found 2 of the 12. The prompt, the script of the
  test and its results are in the report folder
  (`~/Dev/zed-reports/plain-sessions-20261125/classifier`). Claude's own
  question dialog and a permission request still show as before, from the
  registry's status.
* `turn_end` still waits `PLAIN_TURN_WAIT` (25 s) for a plain Claude whose
  file says "active" as it turns idle, which is a turn that Escape ended
  (no Stop hook runs then): left from the judge, and to shorten with the
  next change of that function.
* A Claude that was started by the build with the judge keeps that
  build's hooks until it starts again.

### Behavior by event

| Event | What happens |
|---|---|
| "+" on a project | The sidebar gives the session its id (a UUID) and the tab runs `attach.sh new <id>`, which runs `zed-term claude new <id>` with the title `claude <id>`. The tab is linked to the session when the session shows as running, by that id (`start_jobs`, `link_new_sessions`), as a background session's is by its job. |
| The pointer rests on "+" | `ready.sh` runs `zed-term claude ahead <id>` with the size of the Claude tab in front: a keeper with a new session, behind the session's lock, which ends by itself when no tab came within the limit (`--expire`). The click's tab connects to it. The list leaves the session out by its id, known before the host answered. A project whose panel has no Claude tab in front takes the size such a tab of the window had when a session last started ahead (`last_tab_size`); with none, nothing starts ahead (`ready-session` "no-size" in the usage record) and the click starts the session, in 0.33 to 0.59 s. |
| Fork | `attach.sh fork <id> <copy's id>`, `zed-term claude fork`. |
| Click on a row, the session runs | `attach.sh open <id> take`: the script finds the keeper's state file by Claude's pid, checks that the keeper is that Claude's parent, and runs `zed-term claude open <id> --take`. |
| Click on a row, the session doesn't run | `zed-term claude open <id> --take` starts it (`launch.sh resume`). On this machine the row opens as a preview first, and its first message starts the session through `attach.sh open <id> take`; the box sends the message once Claude's input row shows. |
| Closing a tab, Close Project, closing a window | An idle session with nothing left to do stops unless another window shows it, as a background one: `zed-term stop --idle --only-for`. One that works runs on. |
| Stop | `zed-term stop <name> --session <id>`. The row and the tabs go at the click, as for every session. |
| `/clear` | The keeper's state file follows the new session within a second; the tab's link follows its runner, the keeper's name (`Runner::Job`). |
| `/exit`, and Ctrl+C or Ctrl+D twice typed into the terminal | Claude ends, the tab closes, the row is a session that doesn't run. A background session's tab only left the session. |
| The connection drops | The tab's `ssh` starts again with `open <id> again`: the keeper takes the tab back; a session Stop ended meanwhile says so. |
| The host goes down | The state files stay. A tab that comes back (`again`, `back`, `reopen`) or a click starts the session again under its keeper's name, and one that was working (in a turn, or with a command of an ended turn still running in the background, which Claude Code's registry calls "shell") gets the message that its work was cut off, when the host has been up for less than an hour. `zed-term claude-recover`, which the devbox's boot script runs, does the same for the sessions that were working or had a tab within the last 7 days (`seen=` in the state file: a Mac that
sleeps drops its tabs' connections, and a session it showed on Friday is
still wanted on Monday), so they run again before a Mac connects. The
message about the work that was cut off goes only to a session whose file
was written within the last 48 hours. All of them take the session's lock, so one start happens and one message goes. |
| A tab of an older Zed | Shows a plain session as one that runs in another terminal. |

### Background jobs from before

A session whose background job still runs is shown through `claude attach`
as before. One whose job doesn't run: a tab that comes back by itself
follows the rules for a job (`claude attach` wakes it, unless it was
stopped); a click writes the job's stop file
(`~/.cache/zed-claude/stopped/<job>`, which keeps every Zed's tabs and the
boot script from waking the job) and starts a plain Claude with `--resume`.
The job's folder stays as it is. After that the session is a plain one: its
state file tells the script so. One script at a time decides about such a
job (a lock folder `~/.cache/zed-claude/legacy/<job>`, held for 5 seconds
by a script that may wake the job, until its Claude shows as running): a
tab of one Mac that came back by itself and a click on another, in the
same second, left two Claudes with one conversation otherwise (found in
the review of the code).

### What is left open

* A permission mode chosen with Shift+Tab while the session was idle is
  written only as Claude ends: after a host went down, or after Claude was
  killed, the session comes back in the mode of its last turn's end.
* Where two Macs run different versions of Zed, a tab reaches a keeper
  through the program that keeps it. If that keeper went on to another
  conversation in the second before (`/clear`), the tab's `ssh` starts
  again and says that the session stopped, where the same version would
  have started the conversation you clicked; a second click does.
* Not covered by a test: a Windows host and an Intel Mac (both keep
  background sessions), a turn that an API error ends (`StopFailure`) from
  end to end, and an older Zed beside a new one on the same session.

### Tests

`crates/zed_term`: the state file's rules, the choice between attach,
recover and start, the session check, the stop conditions, the Ctrl+Z
finder and what the turn hooks write. `claude_sessions`:
`tells_the_plain_sessions_zed_term_keeps_on_a_host`,
`a_kept_session_here_is_the_child_of_its_keeper`. `claude_sidebar`:
`test_registry_script_tells_the_plain_sessions_zed_term_keeps`,
`test_turn_end_of_a_plain_session`, `test_attach_titles`, and in
`tests::attach_script` `starts_a_plain_claude_where_zed_term_is`,
`shows_a_plain_claude_its_keeper_runs`,
`a_click_moves_a_background_job_on_to_a_plain_claude` and
`the_launcher_gives_a_session_a_folder_for_its_temporary_files`.

On macOS (the Mac mini, 2026-11-26) the keeper's tests pass and a real
Claude 2.1.332 ran under it in a terminal of its own: start, `/clear`,
stop, Ctrl+Z, a kill with the restart on the same tab, the boot identifier
and the time since boot from `sysctl`, a recovery after a changed boot
identifier, and, while there was one, a judgement by the real model. One fault showed there
alone: macOS refuses to change the wait of a socket whose other end closed,
so a tab that a keeper answered "moved" ended with an error where it must
end with 255 (`attach::set_read_wait`).

End to end on Linux (`~/e2e-sb/scenarios/plain_scenarios.py` on the devbox,
19 scenarios, beside the suites from before, which run for both kinds), and
17 rounds of a real `reboot` of a test instance with working, idle and
stopped sessions. Two faults they found are worth knowing: a Stop in the
second in which Claude starts itself again as a child of the launcher's
program (after its first Code Mode dialog) went to a row without the
keeper's name, so `stop_session` takes the name from the host's fresh
answer; and a session whose registry file and `claude agents` disagree on
the id right after `/clear` was dropped from the list for one read
(`parse_running`).

## Behavior by event

Each table lists what the code does. "Gap" rows are described in
[Known gaps](#known-gaps). Tests are in `claude_sidebar.rs` (module
`tests::clicks` for the click tests, which run a real sidebar against a mock
SSH host on Unix), `remote.rs` and `claude_sessions.rs`. "No test" means only
reading the code supports the row.

### Click on a row

Clicking a row, pressing Enter on it, clicking its pop-up and
`OpenNextWaitingSession` all run `open_session`. It first selects the row,
clears its unseen mark and pop-ups, and drops stale links (see above).
`OpenNextWaitingSession` (cmd-alt-u) goes through the sessions that need
you most urgent first: permission, a question, waiting for your reply,
stopped with an error, then finished; in each kind the one waiting longest
first, from the one after the selected session (`waiting_order`,
`test_next_waiting_session_goes_to_the_most_urgent_first`; before
2026-10-23 in the list's order).

| Kind and host | What happens | Test |
|---|---|---|
| A terminal | Its tab comes to the front, and a tab that watches it takes it over (the click sends Enter); on an SSH host without one in this window, a tab opens with `attach_term.sh open <id> take`: `zed-term` gives it the screen and scrollback as they are (as many lines as `terminal.max_scroll_history_lines`, 10000 by default), and the tab shows the terminal from then on, while a tab elsewhere that showed it watches (since 2026-11-06; with the tmux of older terminals the tab attaches to the tmux server, and gets the output before the screen in its scrollback). One on this machine opens the same way (`attach_term.sh` typed into a new shell with `exec`, so the tab closes with the terminal); one in a tab of its own, where Zed carries no `zed-term` for this machine, is found by its shell's pid, as for a `claude` typed into a terminal, also in another window. | `terminal_scenarios.py` (e2e) |
| A pi session, any host | Opens a tab running `attach_pi.sh open`: a pi already running in its tmux server is attached to, one in your own tmux joined, one running elsewhere shows "This session is running in another terminal", and one that doesn't run starts in its folder (`pi --session <file>`, or `--session-id <id>` before its first message). No preview. See [pi sessions](#pi-sessions). | `pi_scenarios.py` (e2e) |
| Any kind with a linked tab that still holds | Switches to the tab's project and focuses the tab, also when the tab was dragged out of the terminal panel. A tab that shows "watching", as another Zed tab (on Windows also another terminal) took its session, also gets Enter, which takes the session back. | `test_a_remembered_tab_is_focused_while_it_shows_the_session`, `test_a_tab_moved_out_of_the_terminal_panel`, `test_a_tab_titled_after_the_transcript_and_a_dropped_connection` |
| Same session clicked again while its tab is still opening | Ignored, so a double click opens one tab. Not for a preview's tab that waits for Zed to draw it: it has its link by then, and the click brings it to the front as any linked tab (since 2026-11-18; before, that click was ignored too, for as long as the tab waited, see "A preview or a session tab … that opens behind another tab"). For 10 seconds after a tab opened from a row, its link is kept even while Claude has not registered yet; a click after that tab closed in those seconds opens a new one (`opened`; before 2026-11-06 it was ignored, as for a local terminal closed and opened again within 10 s of its start, found by `terminal_scenarios.py`). | `terminal_scenarios.py` (e2e) |
| Not running, local | Opens a preview tab titled after the session as soon as the preview runs, in the project's folder when the session's worktree is gone ("Couldn't start Claude: <folder> no longer exists" when both are gone). The previous preview, the one you last opened with a click, closes if you typed nothing in it, neither in its terminal nor in its message box (a draft it got back doesn't count); previews that reopened after a restart stay. Sending a message in the preview starts Claude in the background with that message and attaches. If Claude Code still has the session as a background job (running, stopped or done, such as one you stopped), the preview says so and attaches to that job, which takes no message; the message box read that note and sends the message again once Claude's input row shows, keeping what you typed meanwhile in the box as the next message (on a Mac the message is on the clipboard too, to paste yourself). When another job has the id the session would get, or the folder is not trusted, Claude resumes interactively in the tab with your message. The preview also shows the messages you sent while Claude worked, which Claude Code writes only as a "queued_command" attachment (`queued_text` in `read_transcript_tail`). The tab opens in a local project of the folder; an SSH project whose folder has the same path doesn't count (before 2026-10-18 it could, and the local session's tab opened in the SSH project). | No test (layout only: `preview.rs` tests; the queued messages: `reads_the_end_of_a_transcript`) |
| Local, with a preview tab linked while the session runs now, as when another window started it | The preview of the session you click isn't kept when a new tab can attach to the session (background or tmux), as it shows the conversation from before: it closes, and what you changed in its box is saved as that session's draft as it closes (`close_tab_keeping_draft`); the session opens in a new tab attached to it, with that draft. A preview that got its message counts as starting it, not as stale, while its title is `claude` or one of its handoff titles, "claude preview: sent" or "claude preview: attach" (`starts_session`), so a click on the session while a preview hands over its message doesn't replace the preview (before 2026-10-18 only `claude` counted, which the preview no longer shows while it hands over). Previews of other sessions stay as they are. A preview of a local session that runs in another terminal, as in Terminal.app, stays, and the click goes to that terminal. Before 2026-10-18 a click only brought the stale preview forward, and then for a while closed the stale previews of every session and saved their drafts under the clicked one. | No test |
| Not running, SSH host | Opens a tab running `open <id>`, opening the folder over the host's connection first when this window does not have it open. The script attaches to a stopped background job Claude Code still knows, or resumes the session interactively in the tab when its job id is taken by another job, or starts it with `claude --bg --resume` and attaches. The tab of a session kept with a worktree starts in the project's folder, and the script goes on to the worktree while it is there, so a session of a removed worktree starts in the project's folder (since 2026-11-19 the script finds that out; before, the sidebar asked the host before the tab started, see "The attach scripts"). A tab whose command fails stays open to show why. Until Claude's input row shows, the tab's box says "Starting Claude…" (since 2026-11-19, see "The message box"). | `test_click_on_each_state_of_an_ssh_session`, `test_a_session_of_a_removed_worktree_and_a_failing_tab`, `test_sessions_with_the_same_title_open_their_own_ids` (what the tab runs); the script's branches: `tests::attach_script` |
| Background, no linked tab, local | Opens a tab whose program is the attach script, which runs `claude attach <job>`, as a tab on an SSH host (since 2026-11-19: `local_attach_command`, `sh <the script's file> open <id> take`, or `env … sh …` with `zed-term`'s variables, with the environment Zed read from your login shell in the folder). Until then the sidebar typed the script's command into a new shell of yours, and every such tab waited until that shell had read its configuration and shown its prompt: of the 309 ms from the project to the tab in a click on a session of the Mac mini on 2026-11-19, Zed took 124 ms to make the terminal and the shell 184 ms to be ready, and the step took 0.35 to 0.7 s on the two Macs in six days, against 0.15 s for a session of the devbox. On a test instance, whose shell starts in 10 ms, the tab was there 18 ms after the click where it took 30 ms, and Claude's input row showed after 117 ms where it took 133 ms (116 ms on its SSH host; the median of 10 clicks each); with a shell made to take 0.3 s to start, as one with a long configuration does, the tab was there after 19 ms where it took 334 ms, and Claude's input row showed after 116 ms where it took 432 ms. The tab is covered until the script draws the session or says why it can't, so nothing of the shell shows (since 2026-11-19, see "The message box"). The tab opens in a local project of the folder; an SSH project whose folder has the same path doesn't count (before 2026-10-18 it could, and the local session's tab opened in the SSH project). | `test_a_tab_of_this_machine_runs_the_attach_script_as_its_program` (what the tab runs, and its link), `tests::attach_script::opens_a_running_background_session_with_its_job` (the script) |
| Background, no linked tab, SSH host | Opens a tab whose task runs the attach script on the host (`open <id>`, then `claude attach <job>`). When this window does not have the folder open, it opens the folder over the host's connection first. The new tab takes the session over: on a Unix host the script gets `open <id> take` and ends the `claude attach` of the other Zed tabs of the session, which then watch; on a Windows host Claude Code does that itself, and the script gets no `take`. A tab from last time or one opening again after its connection dropped gets no `take`, and watches when another Zed tab shows the session. | `test_click_on_each_state_of_an_ssh_session`, `test_click_on_a_session_in_a_folder_this_window_has_not_open`, `test_clicks_after_zed_restarts` |
| Interactive, local, in a tab of this window | Focuses the tab whose foreground process has the session's pid. | No test |
| Interactive, local, elsewhere | Switches to the session's project, opening it in this window if needed, and shows "Runs in another window or app (pid N)" on the row. The tab opens in a local project of the folder; an SSH project whose folder has the same path doesn't count (before 2026-10-18 it could, and the local session's tab opened in the SSH project). | No test |
| Interactive in tmux, SSH host or local | Opens a tab that joins the tmux session (`tmux new-session -t`, ended when the tab closes) and selects the pane. A second click focuses that tab. | `test_click_on_a_session_typed_into_tmux`, `tests::attach_script::joins_the_tmux_pane_of_an_interactive_session` |
| Interactive, SSH host, in a tab of this window where you typed `claude` | Focuses that tab and links it, when Claude titled it after the session and no other session running on the host has that name. | `test_a_claude_typed_into_an_ssh_terminal_is_found_by_its_title` |
| Interactive, SSH host, no tab found | No tab can attach to a `claude` typed into a terminal that neither the sidebar nor tmux started, so the click shows where it runs, as for a session of this machine that runs in another app. With the folder's project connected in this window: switches to it and shows "Runs in another terminal on <host>". Project open but disconnected: "Runs on <host>, but the connection to it is down". Folder not open here (since 2026-11-21): the sidebar asks the host about the folder, through a project connected to it (`remote::folder_on_host`; with none, "Runs in another terminal on <host>, which Zed isn't connected to"). A folder that is there opens as a project over the host's connection, as a click on any other session of the host opens it (`open_project_of_remote_session_elsewhere`, `open_remote_folder_for`); the row shows that it opens meanwhile, and a second click waits for the first. The project opens behind the one in front (`OpenMode::Add`, as the projects that load behind after a start), and once it is open it comes to the front, with the keys in the list and the row saying "Runs in another terminal on <host>", only when you did nothing in the window since the click (`Window::last_input_at` as it was at the click, `shown_click_input`; a click on the same row while it opens counts as the click). When you went on, as back to the box of the session in front, the project stays behind, the keys stay where you are, and the row says "Runs in another terminal on <host>; its project is open behind this one" (since later on 2026-11-21). Asking the host and opening the project take 0.07 to 0.13 s on a test instance and 2.5 s with 150 ms more on each packet: in its first version the project opened in front and the list took the keys whenever the open ended, and a reviewer who clicked such a session on that slow line, went back to the box and typed "say only KEEPTYPING1 and some more words to type" had the window go to the new project in the middle of it; the box kept "…words to t", and the rest and the Enter were lost. A click that opens a project for a tab, as on a background session of a folder not open, already left you where you went: a click outside the sidebar ends its hold on the keys (`mouse_down_outside`), and the project that comes to the front after it goes behind again at once (`keep_later_click_in_front`); the same steps on the same slow line gave Claude the whole message, with the window still on the first project (`typing_goes_on_while_a_background_sessions_project_opens`). The click shows a place and starts nothing on the host besides the project's server: no session in the folder (`opening_remote_folders`), and no shell for the project's terminal panel, which every other panel without a terminal gets (`shown_folders`, for as long as Zed runs; a terminal you ask for there starts as anywhere). The keys stay in the list, where the click was. An open that fails says "Couldn't open its project on <host>: …" and gives the keys back. The host's home folder isn't opened: the row says "Runs in another terminal on <host>, in the home folder, which Zed doesn't open as a project", as Zed would read all of it as a project, and the owner types `claude` in the devbox's home, which has build folders of hundreds of thousands of files. A folder that is gone isn't opened either: "Runs in another terminal on <host>; its folder <folder> is gone". Until 2026-11-21 the row said "Runs on <host>, in a project this window doesn't have open" and nothing opened, a rule of the developer's: on the Mac mini that day the owner clicked the row of "tmp-24", a `claude` typed into a terminal of another app on the devbox, at 08:31:30 and 08:31:33 and three times within 1.5 s at 09:22:05, and got that sentence five times (the usage record's `open-session` and `notice` lines). In its first hours the open started the shell of an empty terminal panel, which took the keys: a reviewer typed "touch /tmp/rv-lost3.txt" and Enter 1.2 s after the click and the shell ran it, each such click left a `zed-term keep … --kind terminal` on the host, the home folder opened as the project "rh" with one more server, and a folder that was gone opened as an empty project with a failed terminal. What the conversation of such a session says can't be read in Zed, and a session of the host's home folder that the sidebar started still opens that folder as a project: see the known gaps. | `test_click_on_each_state_of_an_ssh_session`, `test_clicks_after_zed_restarts`, `test_clicks_while_the_connection_is_down`, `test_click_on_a_session_in_a_folder_this_window_has_not_open` (what the row says for the home folder and for a folder that is gone, with nothing opening; for a folder that is there, what the sidebar asks Zed to open, behind; with that open ended by the test, the project in front, the keys in the list and the row's words when nothing was done since the click, the project behind and the keys left alone when something was, and the row's words when the open fails; no command of a terminal on the host in any of them; see Tests for what the test stands in for), `test_a_project_opened_to_show_a_session_gets_no_shell` (each failed before its change); in `list_actions_scenarios.py` (e2e, Claude Code 2.1.330) `a_session_typed_elsewhere_opens_its_project` (the project in front, the processes started on the host, where keys typed after the click go, and the two folders that don't open) and `typing_goes_on_while_a_project_opens` (a message typed into the box of the session in front while the project opens on a slow line reaches Claude whole) |
| Interactive, SSH host, in a tab the sidebar opened | Focuses that tab: the link follows `/clear` and `/resume`, and titles that name nothing known keep it. | `test_an_interactive_ssh_tab_keeps_its_link` |
| A kind that opens a tab on an SSH host, while Zed is reconnecting to the host | Has Zed's connection try again at once, rather than after the wait between its attempts (up to 30 s; `connect_again_now`, `RemoteClient::retry_now`), and shows "Zed is connecting to <host> now. The session opens once it is connected." (before 2026-10-23 "Zed is still connecting to <host>…", and the next attempt came only after the wait). The click is kept (`open_once_connected`, since 2026-11-19): the sidebar looks every 0.2 s whether the project is connected, and opens the session then as the click would have, within 30 seconds of the click (`OPEN_ONCE_CONNECTED`; Zed tries a host again every 30 seconds at the latest, and the click has it try at once) and unless you pressed a key, clicked or scrolled in the window since (`Window::last_input_at`): you are somewhere else then, where a tab that opens by itself would take the keys from. The last such click counts, and opening any session ends the wait. A click on a session that ran asked to show it, so its open waits for a read of the host that started after the project was last seen without its connection (the sidebar's reader notices a connection within 3 seconds, `POLL_INTERVAL`, and reads then), and a session that no longer runs by that read gets no tab: the row's message, which a toast shows too as the row leaves the list, says "“<title>” ended while Zed was connecting to <host>, so its tab didn't open." (since later on 2026-11-19). Until then the open came at once, by the list from before the connection dropped, and its attach script, which a click's `take` tells to start a stopped session again, started a session you had stopped on another Mac since the click: what you do in this window ends the wait, and what you do on another Mac only the host tells. When no such read came within the 30 seconds, the row says "Zed hasn't read what runs on <host> yet. Try again in a moment." A session that didn't run at the click opens as soon as the project is connected, and starts, as the click asked. When the 30 seconds pass, the row says "Zed is still connecting to <host>. Try again once it is connected."; an attempt that ends without a connection, as when Zed gives up or you cancel its dialog, ends the wait without a word, as the project's own dialog or overlay tells why. Until 2026-11-19 the notice ended "Try again once it is connected." and the click was lost: on the MacBook Pro on 2026-11-18 at 22:18:41, after the Mac woke, a click on a session of a project that was still connecting opened nothing, and nothing told when to click again (the one such click in six days of the usage record). A new session or fork there still gets "Zed is connecting to <host> now. Try again once it is connected." and isn't kept. A tab of the session that lost its connection stays, as it still tells why and nothing could open in its place yet. | `test_a_click_on_a_reconnecting_host_tries_again_at_once` (the try, the notice and the tab once connected), `test_a_click_while_connecting_again_opens_unless_you_went_on` (a key since, the last of two clicks, the 30 seconds), `test_a_click_kept_while_connecting_starts_no_session_that_ended` |
| A kind that opens a tab on an SSH host, when the project's server is gone | Opens the project again as Zed's Reconnect does: the new project opens first, through Zed's connection dialog, which may ask for a password, with the stale one's saved workspace, then the stale project goes unless its unsaved changes wouldn't come back (see "Several windows and Macs"), and the tab opens. A connection that fails shows Zed's "Failed to connect over SSH" dialog with Retry and Cancel; after Cancel, as after a Cancel in the connection prompt or while the server starts, the stale project stays and the row says "Couldn't start Claude: opening the project again was cancelled". The project's Disconnected overlay goes before the new project opens, as its own Reconnect does, since it would refuse the connection prompt (before 2026-10-18 a click while it showed opened nothing and said "cancelled") (`test_an_open_while_the_disconnected_overlay_shows`). When nothing opens in its place, the overlay comes back on the stale project, with its Reconnect button but without reopening by itself (`test_the_overlay_comes_back_when_the_open_gives_up`). Zed's own Reconnect, from the overlay's button or by itself once the server is gone, brings the overlay back the same way when nothing opened (`test_the_overlay_comes_back_when_its_reconnect_gives_up`), unless another open of the project still runs. When the project was in the back of the window, the project in front before goes back in front when nothing opens, unless you went to another project meanwhile, and the keys go back to what had them before the click, as the Claude box you typed in: the click gave them to the sidebar's list, so the sidebar notes what had them as you type outside it and as you click in it, except while a tab opening takes what you type or the keys are in the dialog of a connection the sidebar's opens make (`keys_in_passing`, `keys_in_opens_dialog`); in a dialog that was there before, the keys are where you are, and the sidebar notes them (`keys_outside`) and gives them back there (`test_a_cancelled_open_of_a_project_in_the_back_keeps_the_front_one`, `test_a_cancelled_open_leaves_you_in_the_project_you_went_to`, `test_keys_go_back_after_a_cancelled_open_of_a_project_in_the_back`; before 2026-10-18 they stayed on the list, where Enter opened the session again). A project in the back of the window that loses its connection shows its overlay too, without taking the keys from the project in front. An open that finds Zed's Reconnect already opening the project anew returns at once; the sidebar then keeps the tabs it queued for the project Reconnect opens, and says "Couldn't start Claude: Zed is opening the project again already. Try again once it is connected." The project's other session tabs, which lost their connection too, wait for the project that takes its place; the one that was in front of its pane and the one that had the keys come back so, as after a restart (the click queues them with the front and keys they had, and the release callback adds what it knows, `tabs_in_front`, `tabs_with_keys`), but in a project where you clicked a session, that session's tab stays in front with the keys; their sessions open again in the new project as after a restart; the 60 seconds before a saved tab may open in another window start again (`shared.started`, see "Zed starts again"). A second click on a session of the folder while the project is being opened anew gets the notice of a project that connects again, "Zed is connecting to <host> now. The session opens once it is connected.", and is kept as that click is, see the row above (`replacing_folders`; before 2026-10-18 it opened the folder a second time, and until 2026-11-19 it was told to try again). If the opening fails or you press Cancel (in the connection prompt or after a failure, which Zed counts as no error), the tabs it queued are withdrawn, and the row says "Couldn't start Claude: opening the project again was cancelled". The clicked session's dead tab stays until the new tab is linked, which closes it and hands its draft over; after Cancel it is still there, like the folder's other dead tabs. The tab that takes the project's place is the newest of the folder's projects that isn't disconnected. A click while Zed's own Reconnect opens the project anew, also the one it starts by itself once the server is gone, gets that notice and is kept too, and a Reconnect while the sidebar opens it does nothing: a second open of the same project returns at once (`recent_projects::is_being_reopened`), as it would open the folder twice with a second server (`test_a_click_while_zed_opens_the_project_anew_waits`). The sidebar's own open of a folder closes only the connection prompt it showed. Since 2026-11-19 a project behind the one in front that has session tabs opens anew by itself once a connection to its host runs (see "The host reboots"), so this click is left for a host without a connection, a project without a session tab, and one whose opening behind failed. | `test_clicks_while_the_connection_is_down` (it answers Cancel in Zed's prompt and checks that the old project stays, that another tab of the project waits during the replacement and is withdrawn after Cancel, and the notice; the tab after a new connection: no test) |
| A kind that opens a tab on an SSH host whose folder this window does not have open | Uses the connection options from the cache, the window's remembered projects, another project on the same host, or a project of another window connected to the host (as a new empty window that opens a session another window shows, before that host's sessions were listed and cached: before 2026-10-18 it said it didn't know how to connect for the first seconds; found by the scripted Linux scenario `stop_across_windows`); without any, "Couldn't start Claude: this window doesn't know how to connect to <host>". Zed shows one connection dialog in a project at a time, and a connection that finds another connection's dialog there fails with "Zed is still connecting in this window. Try again once it is connected.", also once that connection is up: the dialog belongs to it until its open is done with it (`RemoteConnectionPrompt::set_cancellation_tx` refuses a prompt that holds a cancel; before 2026-10-19 it took the dialog over, replaced its cancel, which cancelled the first connection, and asked its password there; this holds for Zed's own Open Remote, the project picker and every other open). The sidebar's opens wait for such a dialog to go before they connect, also when they replace a dead project, also with a connection to the host running, as replacing always shows a dialog, at most 2 minutes (`wait_for_connection_dialog`, `ANOTHER_CONNECTION_TIMEOUT`), then fail with that message. The title bar's project picker shows a failed open, not a cancel you made. `dismiss_connection_modal` leaves a dialog whose connection still runs: dropping it would cancel that connection. | `test_click_on_a_session_in_a_folder_this_window_has_not_open` (another project on the host; the error: no test) |
| A session with a dead tab (its attach script ended with an error) | The session opens in a new tab; once that tab is linked, the new tab takes the dead tab's place when both are in one pane (`replace_dead_tab`; before 2026-10-23 it stayed where it opened, after the tab in front), the dead tab closes, and what you changed in its box is saved as the session's draft as it closes (`close_tab_keeping_draft`), before the new tab's box reads the draft, so the new box gets it (before 2026-10-18 the click closed the dead tab first). A tab from last time of the session, as one of a project that a kept stale project's replacement reopens, also closes its dead tab once it is linked, keeping what you changed in its box, so closing the new tab doesn't leave the dead one to come back at the next start. While Zed reconnects to the folder's host, the dead tab stays and the click waits for the connection (see "while Zed is reconnecting to the host"). | `test_a_tab_titled_after_the_transcript_and_a_dropped_connection` (the reconnecting case: no test) |
| A preview or a session tab (local or SSH) that opens behind another tab, as when tabs from last time reopen | A tab behind another isn't drawn yet. Its terminal has no size until Zed draws it: on macOS and Linux Zed opens a terminal's PTY at 0 by 0, the size a terminal has until someone sets one, and gives it its size when it first draws it, also when that is the stand-in size of 6 rows of 100 columns its grid has until then (`Terminal::pty_size_unknown`, since 2026-11-06; on Windows a PTY needs a size, and a tab to a Windows host keeps the stand-in, `SpawnInTerminal::sized_before_drawn`, as Windows makes a terminal of 0 by 0 one of 120 by 30). A program in it can tell it has no size (`stty size` says `0 0`; shells and most programs take 80 by 24 until then). A session that `zed-term` keeps, on an SSH host or here, shows in the tab at once: the tab connects, gets the screen at the session's size, and its size counts once Zed draws it (see Terminals, Tabs). Without `zed-term`, the attach scripts wait until the tab has a size, as when you switch to it, and the size stayed for 0.1 seconds (`wait_for_size`). A preview lays the conversation out for its tab's width, so it waits until Zed drew the tab (`drawn_size`). One a click opened comes to the front of its pane when it isn't drawn within half a second, and again every half second for 3 seconds (`UNDRAWN_TAB_TO_FRONT`, since 2026-11-13): in a window that just opened, the shell Zed's terminal panel starts with can come after the preview's tab and cover it, and the preview then waited behind it for good while its row did nothing more on a click (`stale_preview_two_windows` failed 6 of 9 times with three slots at once before, and passed 12 of 12 after). A preview from last time isn't brought forward, as the tabs from last time keep the order they had, so it waits behind the others until you switch to its tab or click its row. The click finds the tab by its link, which a preview's tab has once its shell is ready, before this wait (since 2026-11-18, `start_in_terminal`, `shell_started`), and brings it to the front with the keys, where Zed draws it and the preview gets its conversation and its box, which takes the keys. Before, the link came only once the tab's command was typed, after the wait, while the session's id stayed in `opening`, where a click is ignored: the row could not show a tab that was there. The wait for the shell before the link is at most 5 seconds, and a click in it is ignored as before, since the keys it would bring would go into that shell. On 2026-11-18 on the Mac mini a click on a project's "+" opened the project, two previews from last time came back behind another tab, and 10 clicks on their two rows within 12 seconds opened nothing, with no notice; one such tab waited 8.3 hours on 2026-11-15 and one 112 seconds on 2026-11-17, until another tab of the pane closed. While such a tab waits, its row shows no spinner (see "The list"), the tab still counts as one from last time that is opening, so a quit brings it back (`restoring`), and its open asks every 50 ms whether Zed drew it (see the known gaps). A tab closed while it waits ends its open, which takes its link back (`test_a_click_shows_a_preview_from_last_time_that_waits_to_be_drawn`). A tab with a box, also one in front, gets the rows its box will hide before it is first drawn: the most any other tab of the panel hides (a preview's box hides fewer), else 6 (`FIRST_EXTRA_ROWS`, Claude's empty input row, its rules, a footer row and the box's spare rows), so that Zed draws it at its final size at once (`preset_box_rows`). A tab of this machine, into whose shell the sidebar types the script, is set up the same way since 2026-11-19: its terminal holds its size from before the tab is added until its box is attached (`TerminalPanel::add_terminal_shell_with`), so the shell has no size while it starts, as the shell of a tab behind others, and the tab keeps the rows for its box while the shell waits for the script (`set_clip`). Before, Zed drew the tab as soon as its shell was there, without box or rows, and the box took the rows away again as it was attached: it shows all the rows of a local tab that is back at its shell, as after `/exit`, and a shell that hasn't run the script yet looked the same. So a session on this machine started with 6 rows fewer than its tab ends with, 42 and then 48 about 0.2 s later (each of 4 clicks on a running session and of 3 on "+" on a test instance), with Claude's own input row and footer above the box in between, and the tab in front as Zed started with six tabs gave its session 46, 42 and 48 rows, 0.2 s apart. Now the rows go only once a program other than the shell was in front of the tab (`Terminal::shell_runs_program`). On macOS, where the tab's own process is `/usr/bin/login` and the shell is its child, that is asked only once the shell's process is known: for a few hours of 2026-11-19 the box compared the process in front with `login`'s until the terminal had seen the shell, so a box attached before that took the shell itself for the script and gave the rows back as soon as the shell showed the typed command, and the session again started with 6 rows fewer (found by reading the code in the review of that fix; the order of events is in `the_shell_is_no_program_it_started` in `crates/terminal/src/pty_info.rs`; not yet seen or measured on a Mac). On the test instance a session of this machine then got 48 rows at once in 4 of 4 clicks on its row and 3 of 3 on "+", its screen showed 158 ms after the click on a row (354 ms before, with 3 pictures on the way where there were 8) and 286 ms after one on "+" (570 ms), and the tab in front as Zed started with six tabs kept its session's size and showed it 368 ms after the start (807 ms). A preview's tab isn't held, as its script waits until Zed drew it (`a_local_tab_keeps_its_rows_until_its_script_ran`, `terminal_view::terminal_panel::tests::test_a_shell_is_set_up_before_its_tab_is_added`). Since later on 2026-11-19 the tab of a Claude session of this machine runs the attach script as its program and is set up as a tab on an SSH host is; what is said here of a shell holds for the tabs whose command is still typed, pi's and a terminal's. The rows of that clip are as high as the terminal's font makes them also before Zed first drew the terminal (`TerminalView::row_height`, since 2026-11-13): its bounds are a stand-in with rows of 5 px until then, so the first frame had 4 rows fewer than the next, 44 and then 48, and a session whose attach script started between the two frames changed size twice and drew its screen twice. With six test windows at once that showed in 8 of 60 restarts (`back_tab_size_after_restart`; 7 of them this way) and in 1 of 60 after (`terminal_view::tests::a_clip_before_the_first_frame_gives_it_its_rows`). The one left was a frame between Zed's terminal panel adding the tab and the sidebar giving it its rows and its box in the step after: it drew the tab without either, 2 rows shorter here, and that size went to the session until the next frame, or, for a tab that then went behind another, until you switched to it (a log of each layout told the order: the tab's first layout with no clip and no box, then the sidebar's step finding its terminal drawn at 46 rows, then the box, then 48). So the tab's terminal holds its size from before its tab is added until its box is attached, and the frames in between leave the terminal as it is: unsized and not drawn (`Terminal::hold_size`, a hold that goes with the block that sets the tab up, also when a step fails; `TerminalPanel::add_terminal_task_with` runs the sidebar's step before the tab is added; since 2026-11-13). With that the scenario passed 60 of 60 (`terminal::tests::test_a_held_size_reaches_the_pty_once_released`). Before 2026-11-06 a tab took the size of the Claude tab in front of it, a saved size or none, and its attach script waited until the tab was 10 rows tall, so a session tab that reopened behind another showed "Waiting until this terminal is 10 rows or taller to show Claude." and connected only once you switched to it (`size_like_front_tab`, removed). | `terminal::tests::test_pty_has_no_size_until_drawn`; `test_a_click_shows_a_preview_from_last_time_that_waits_to_be_drawn` (the click on a waiting preview's row; it failed before 2026-11-18); `zed-term` with tabs at 0 by 0 in ptys (`drive-size.py`, 2026-11-06); checked end to end |
| The tab of a preview is resized while it shows | The script clears the screen and draws the conversation, the input, the rule and the hint again (a `WINCH` trap; the input with the rules above and under it and the hint go to the bottom rows, or right under a conversation longer than that, as the script counts the conversation's rows at the terminal's width (see the message box), so the box covers them as it covers Claude's input row), since redrawing only the input leaves pieces of the old rows behind once the terminal rewraps them. The rule and the hint follow the new width; in a tab narrower than the hint, its two parts go on rows of their own, broken at spaces. The conversation keeps the width it was laid out at, so it wraps when the tab gets narrower. A new preview tab no longer resizes after it drew: see the message box's preview paragraph. | No test; checked end to end |
| A tab opened in a project the sidebar just opened | The sidebar waits until the project's terminal panel has brought back its tabs from last time (up to 10 seconds), adds the session's tab, closes the shell tabs that nobody used yet (`close_idle_shells`), and once they are gone focuses the session's tab, so the tab bar scrolls to it. Its own tabs, which it marks as not restorable, are never closed this way, also while their command is still starting. Tabs from last time that reopen meanwhile are in the pane a moment before they are marked, so the sidebar first waits until every shell it is adding is marked (`adding_shells`, up to 5 seconds). | No test; checked end to end |

A notice longer than about 36 characters is also shown whole in a toast, as
the row cuts it off.

### New session and fork

| Event | What happens | Test |
|---|---|---|
| `claude_sidebar::NewSession` (⌥⌘N, since 2026-11-13) | A new Claude session in the folder of the project in front, as the "+" on its header starts (`new_session_in_front`); with no single folder in front, a toast says to open one. Before, a new session needed the mouse on a header. | `test_new_sessions_in_a_folder_link_by_their_jobs` |
| "New Terminal" in a project's right-click menu, on this machine and SSH hosts other than Windows (until 2026-11-15 also ">_" on the header, left of π and "+") | The sidebar picks the terminal's id and opens a tab in the project's folder, opening the project first if needed. On an SSH host the tab runs `attach_term.sh new <id>`, whose `zed-term` starts the keeper and its shell (`$SHELL -l`) and records it in `~/.cache/zed-term/kept/<id>` (without `zed-term`, the shell runs in the tab and records itself in `~/.cache/zed-term/running/<id>`; until 2026-11-06 a tmux server of its own with tmux 3.4 kept it); on this machine the sidebar copies its `zed-term` into `~/.cache/zed-term/bin` (each copy through a file of its own since 2026-11-19: tabs that came back together at the first start of a new build wrote one file, and one of them on the Mac mini started without `zed-term`; `terminal_driver::tests::tabs_that_open_together_all_put_the_program`) and types `exec sh attach_term.sh new <id> ...` into the new tab's shell, so the terminal is kept the same way (since 2026-11-06); without a `zed-term` for this machine the tab is a shell, whose pid the sidebar records. No box, as you type into the terminal, and so no rows hidden for one (before 2026-11-06 a terminal's tab got the rows a box hides, and its top rows were out of view). Terminals have no Fork. | `terminal_scenarios.py`, `test_a_terminal_goes_first_under_its_project` |
| `workspace::NewTerminal` (Ctrl-~, Cmd-N in a terminal on macOS, the "+" of the terminal panel), since 2026-11-13 | The same terminal as "New Terminal" in the menu of the project in front (`shell_for_panel` with `asked`, from the terminal panel's starter, see [Terminals](#terminals)), so it has a row and is kept like one. Not for a project with several folders or on a Windows host, and not with `local` set (a shell on this machine in an SSH project): those get the panel's plain shell as before, which has no row. | `empty_project` in `panel_scenarios.py` (e2e) |
| A project's terminal panel opens without a terminal: the panel is shown and has no tab, as when a project opens with `terminal.starts_open` (the user's setting), when Zed brings a project back whose panel held only the sidebar's tabs, or when you toggle an empty panel, since 2026-11-13 | The sidebar starts one of its terminals there, in the project's folder, once the list of the project's machine came in (its terminals on an SSH host, the first scan of this machine's), unless a tab is on its way to the panel: one that is opening (`opening`), one from last time still to come back (`reopen`), or one of another project of the folder in this window, as the project whose server is gone while Zed opens it anew, whose tabs move over, for up to 30 s (`SHELL_FOR_PANEL_WAIT`, `tab_is_coming`). What the panel asked for is over once it has a tab or isn't shown any more (`panel_wants_shell`): a tab that came and that you close, which closes the panel, starts nothing later (found with `watching_after_other_tab_closed_remote`, where a terminal came up 7 s after the last tab closed). So the tabs from last time come back rather than one more terminal with each restart, and a click on a session of a project that isn't open opens the session's tab alone. In the project in front the terminal takes the keys, as the panel's shell did; in one behind it opens without coming forward. Before, Zed's panel started a plain shell there, with no row, and the project it was the only tab of wasn't listed while only running sessions show. | `test_an_empty_terminal_panel_gets_a_terminal_with_a_row`; `empty_project`, `ssh_project` in `panel_scenarios.py` (e2e, both through a restart) |
| "New pi Session" in a project's right-click menu, shown where pi is installed (until 2026-11-15 also π on the header, left of "+") | The sidebar picks the session's id and starts `attach_pi.sh new <id>`; the tab is linked to the id at once. "Fork Session" on a pi row runs `fork <new id> … <id>` (`pi --fork <file> --session-id <new id>`). | `pi_scenarios.py`, `test_a_new_claude_tab_does_not_take_a_pi_session` |
| "New Claude Session" (+) on a project header | Opens the project if needed and a tab running the attach script with `new`: `claude --bg --dangerously-skip-permissions`, then `claude attach`. The script titles the tab `claude <job id>` once `claude --bg` started the job, and the tab is linked to that job's session when it shows up as running (see the link table). Folder not trusted: Claude runs interactively in the tab. | `test_new_sessions_in_a_folder_link_by_their_jobs`, `test_an_interactive_ssh_tab_keeps_its_link` (the linking), `tests::attach_script::runs_claude_in_the_tab_in_a_folder_not_trusted`, `tests::attach_script::new_and_forked_sessions_name_their_job_in_the_title` |
| The pointer rests on a project's "+" for 60 ms (`READY_HOVER`), in a project this window has open: on an SSH host other than Windows that is connected (since 2026-11-13), or on this machine (since 2026-11-19) | The sidebar starts the project's next session on the host right then, ahead of the click (`hover_new_session`, `prepare_session`, `remote::start_ready_session`, `ready.sh`): Claude Code takes a quarter to half a second to set a session up, which a click on "+" waited for until then, with the tab and its box there after 16 ms and Claude's screen after 0.26 s on a test instance with other sessions running (0.47 s with none, as Claude's background service has no spare process then) and 0.6 to 1.0 s until the row on the user's MacBook. `ready.sh` runs `claude --bg` in the folder and keeps the job under a name the sidebar chose (`~/.cache/zed-claude/ready/<name>`); with `zed-term` on the host and a Claude tab in front in the project's terminal panel, whose size the new tab will have (`front_tab_size`), it also starts `claude attach` under a keeper of that size, so the click's tab only connects. Without that size the tab attaches itself, as Claude would draw for 80 by 24 first and again once the tab has its size, 0.25 s later. The session gets the environment a Zed tab gives (`TERM_PROGRAM` and the terminal settings' `env`). The list of every window of this Zed leaves the session out while it waits (`SharedState::ready`, by its job, the start of its id). One waits on a host at a time: starting another ends it, and `ready.sh` ends one no click took within 60 s (`READY_LIMIT`) with `claude stop` and `claude rm`, unless somebody wrote to it meanwhile, as on another Mac, whose sidebar lists it. Nothing starts ahead in a folder Claude Code doesn't trust (`claude --bg` refuses, and the click's tab asks), while a new session of the folder is opening, or when one started in the last 30 s still waits (`READY_FRESH`). The pattern is the one web pages use to make a click on a link feel instant (instant.page loads the page 65 ms after the pointer came to rest on its link). On this machine `ready.sh` runs the same way, as a command of Zed's here (`remote::start_ready_session`, `run_here`): with the environment Zed read from your login shell in the folder and the variables a tab gives, with this machine's `zed-term` as the keeper, and with `~/.cache/zed-claude/ready` here; one session waits on this machine at a time, apart from the one of each host. Until 2026-11-19 nothing started ahead here, for no other reason than that the command went over a host's connection, and a new session of this machine began at the click: on the two Macs Claude's input row showed 2.1 to 2.6 s after a click on "+" (12 clicks in six days), against 0.23 to 0.28 s for a session of the devbox. On a test instance, with the pointer resting 0.4 s before the click, Claude's input row showed 18 ms after the click where it took 274 ms, and the row was linked after 64 ms where it took 450 ms (the median of 10 clicks each; 20 ms and 20 ms on its SSH host); a click as the pointer arrives took 243 ms, the time Claude Code takes to set a session up, as on the host (254 ms). With a shell made to take 0.3 s to start, the row showed after 20 ms where it took 564 ms; both numbers before are from the build that still typed the script into a shell (see "Background, no linked tab, local" in the click table). | `test_a_session_starts_ahead_on_this_machine` (this machine: the command, its folder and its file), `tests::attach_script::a_session_started_ahead_ends_at_its_limit_unless_taken`, `starting_ahead_ends_the_session_that_waited`, `nothing_starts_ahead_in_a_folder_not_trusted`, `the_keeper_starts_ahead_when_the_size_is_known`; `rest_without_click` in `ready_scenarios.py` (e2e) |
| A click on "+", the menu's "New Claude Session", `claude_sidebar::NewSession` or `zed claude new` in a folder where a session started ahead waits, for at most 45 s (`READY_FOR`) | The click's tab takes that session (`take_ready`; the attach script with `new <name>`, which renames the waiting file, so that the limit leaves it alone), is linked to it at once (see the link table), and the list shows it from then on. With the pointer resting 0.4 s before the click Claude's screen showed 26 ms after the click and the row 29 ms after it on the test instance, with 0.25 s 56 ms and 180 ms, with 0.15 s 152 ms and 276 ms, with none 256 ms and 380 ms, as before. A click that comes while Claude Code still starts the session waits for it in the tab's script (up to 5 s, while `<name>.starting` is there) and starts no second one; one that finds nothing under the name, as after the limit, starts a session itself. | `test_a_session_started_ahead_shows_once_a_click_takes_it`, `test_the_tab_of_a_session_started_ahead_is_its_own_at_once`, `tests::attach_script::a_click_takes_the_session_started_ahead`, `a_click_starts_a_session_when_none_waits`, `a_click_waits_for_the_session_being_started`; `rest_then_click`, `click_without_rest`, `click_while_starting`, `first_session_of_a_project` in `ready_scenarios.py` (e2e) |
| A second new session or fork in the same folder while the first is still starting | Starts at once, also from another window or Mac: each tab links to the job its script named (before 2026-10-23 it was refused with "Wait until the new session in this folder has started.", and the folder was held from the click on, also while a connection dialog hung). | `test_new_sessions_in_a_folder_link_by_their_jobs` |
| "Fork Session" on a row (not shown on a row of a session without a title of its own: one titled "New session", or a fork before its first message) | The same with `fork <id>`: `claude --bg --dangerously-skip-permissions --resume <id> --fork-session`. The fork gets a new session id and the original stays untouched. The sidebar keeps the ids of the forks it started (`forks` in `claude_sidebar.json`) and, since 2026-11-03, the session each was forked from (`forked_from`), so the tab reads "<title> (fork)", also on SSH hosts, whose lists don't tell forks apart, and the row goes under its original from the start (see "Forks under their original"). Before its first message a fork has no transcript and so no title of its own, while its tab shows its original's whole conversation: until then its row and its tab go by its original's title (`shown_title`, since 2026-11-19), which becomes its own with that message; the card's second line says "Waiting for your first message", the title stays dimmed and the row has no Fork, as before. Until then the row read "New session" and the tab "New session (fork)", and two or three forks made one after the other couldn't be told apart but by where they were (seen on a test instance on 2026-11-18). A search goes by the same title, so the original's finds such a fork and "new" doesn't (for some hours of 2026-11-19 the search still went by "New session (fork)", and the original's title left out the row that showed it). The Ctrl-Tab switcher, a pop-up and the Stop prompt still name such a fork "New session (fork)", by `display_title` alone, and `zed claude ls` and `rows` "New session". Claude Code itself adds " (fork)" to a custom title each time it forks a session, so a fork of a fork carries several; the row shows one (`display_title`; before 2026-10-23 a title such as "Kiwi (fork) (fork) (fork) (fork)" got a fifth). | `test_a_fork_is_marked_on_an_ssh_host` (also the title before the first message), `tests::attach_script::forks_in_the_background`, `test_display_title_shows_one_fork_mark` |
| You open an SSH folder from this window (Add Remote Project, "Open in Claude Sidebar" in a remote project, or the remote projects dialog) | Within 10 minutes of opening the dialog, when the folder's project joins and no session runs in it, a new session starts there, so the folder shows while "only running sessions" is on. Folders the sidebar opened itself to show a session don't count, and nothing starts when the running sessions can't be read. | No test |
| A start fails | Toast or row notice "Couldn't start Claude: <error>", for pi "Couldn't start pi: <error>" and for a terminal "Couldn't start the terminal: <error>" (`notice_name`, since 2026-11-18; before, every one said "Claude", as the notice was written when Claude's were the only sessions; `test_a_failed_start_names_the_terminal_or_pi`). What you typed while the tab opened (see "A new tab opens" in the message box) goes to the clipboard, and the message ends with "What you typed is on the clipboard." After a click's open fails or is cancelled, when no later click came, the keys go back from the sidebar's list to what had them before the click, when that is in the project in front, in a pane or a panel such as the terminal panel with a Claude tab's box, and only while the keys are where the open left them, on the sidebar's list, as after a Cancel in Zed's connection prompt: when you moved them since, as into the sidebar's search field, they stay there (before 2026-10-19 they were taken from the search field). A zoomed panel counts as part of the project in front (`panel_focus_handle`; before, the keys stayed on the sidebar list). The keys stay in the sidebar's list when the open left another project in front or a later click took them, also after replacing a project whose server is gone, which gives the keys back for the click that opened it only, by its own number; a tab that comes back by itself gives none (before, it used the latest click's number) (`give_keys_back`, `keys_outside`, `test_keys_go_back_after_a_failed_open`; before 2026-10-18 the keys went back only after replacing a project whose server is gone; for a while on 2026-10-19 only a center pane counted, and keys from the terminal panel stayed in the list). When `claude --bg` itself fails, the attach script prints "Claude couldn't start in the background:" with Claude's output and ends with an error (`attach.sh`, and `attach.ps1` on Windows hosts, which before 2026-10-18 waited for a key there and then closed the tab), so the tab stays and shows it, nothing waits for the session any more, and a message in the tab's box doesn't go to the script (before 2026-10-18 the script waited for Enter, so on an SSH host + in the folder stayed blocked for up to 15 minutes, and the box's next message closed the tab). | `test_clicks_while_the_connection_is_down` (the clipboard and the script's error: no test) |

### Inside a running session

| Event | Kind | What happens | Test |
|---|---|---|---|
| `/new`, `/resume`, `/fork` in pi | The same pi goes on to another session; the link follows by the runner (its tmux server's name, or its pid and start time). `/resume` to a session another pi runs is refused by the extension. | No test (e2e covers the process staying the same) |
| Claude retitles the terminal ("✳ Claude Code" at start and after `/clear`, "✳ <AI title>" after the first prompt) | Any SSH kind with a linked tab | The link holds: a title only drops it when it names Claude's list of sessions or another running session. | `test_an_interactive_ssh_tab_keeps_its_link`, `test_a_tab_follows_its_job_through_clear`, `test_title_shows_other` |
| You switch the tab to Claude's list of sessions (title "claude agents") | Background, SSH | The link is dropped and the tab gets the label `claude`; the next click opens the session in a tab of its own. | `test_a_remembered_tab_is_focused_while_it_shows_the_session` |
| `/clear` or `/resume` | Any kind with a linked tab | The link moves to the session the same runner shows now (the same job, or the same `claude` by pid and start time), and so does the opened row; the tab label follows. | `test_a_tab_follows_its_job_through_clear`, `test_an_interactive_ssh_tab_keeps_its_link` |
| `/clear` or `/resume` | Interactive, local, any tab | Clicking the new session finds the tab by pid. | No test |
| `/clear` | SSH | A conversation that only had `/clear` is left out of the host's list of earlier sessions, so no row is titled "/clear". | No test |
| Ctrl+Z (detach) | Background, SSH Unix host | The attach script ends with the exit code of `claude attach`; when that is 0 the tab closes. The session keeps running: a tab whose script has ended does not stop its session. | No test |
| Ctrl+Z (detach) | Background, Windows host | `attach.ps1` sees the session still running and shows it in "watching" mode until you press Enter, which attaches again. | No test |
| Another Zed tab takes the session over | Background, Unix SSH host without the sidebar's `zed-term` or tmux 3.4, or local without `zed-term`, as on an Intel Mac (with `zed-term` the keeper hands the session over and the tab watches a live view, and with tmux 3.4 every tab of the session shows it live, see "The attach scripts") | That tab's script ended this tab's `claude attach` (exit code 143); the script resets the terminal modes Claude left on (synchronized output, mouse reports, focus events, bracketed paste, the hidden cursor, the alternate screen) and its raw input (`stty sane`; before 2026-10-27 the input stayed raw, as the ended `claude attach` doesn't restore it, so Enter sent a carriage return that never ended the wait, and the tab, a click on its row and its message box could never take the session back; found on the Mac mini), titles the tab `claude (watching)`, shows "Shown in another tab or on another Mac. Press Enter to show it here." (since 2026-11-18; from 2026-10-27 "Another Zed tab opened this session. Press Enter to show it here.", which had you look for that tab in this window when it was most often on another Mac; before 2026-10-27 "This session is open in another terminal.", which stayed after that tab closed and the session stopped) and waits. Enter, a click on the row (which sends Enter) or a send from the tab's message box takes the session back the same way. A `claude attach` you started yourself in another terminal is left alone, and the size claims of the message box still settle that case. | `tests::attach_script::a_tab_taken_over_watches_until_enter`, `tests::attach_script::take_ends_the_attach_of_other_zed_tabs_only`, `tests::attach_script::a_tab_watches_while_another_zed_tab_shows_its_session`; with Claude Code 2.1.309 in two ptys on 2026-10-23 |
| Ctrl+Z (detach) | Background, local | As on a Unix SSH host since 2026-11-19, as the attach script is the tab's program here too: the script ends with the exit code of `claude attach`, and when that is 0 the tab closes. The session keeps running, and a click on its row opens it in a new tab. Before, the tab went back to the shell the script was typed into, with all its rows showing and "Claude ended" in its box. | No test |
| `/exit` | Interactive | SSH: the tab's task ends; without an error the tab closes, with an error it stays to show why. Local: a terminal where you typed `claude` is at its shell again; the tab the sidebar opened for a new session in a folder Claude Code doesn't trust, whose attach script runs `claude` itself, closes as an SSH tab does (since 2026-11-19; before, it went back to its shell). The row becomes a plain row. | `test_a_session_of_a_removed_worktree_and_a_failing_tab` (failing tab) |
| `/exit` | Background, any host | Claude Code 2.1.300 treats it as "Detach from this background session": the session keeps running and the tab shows Claude's list of sessions. The link is dropped by the title ("claude agents") at the next click on a row, for SSH and local tabs alike (`tab_shows_other`, see the link rules), the SSH tab gets the label `claude`, and that click opens the session in a new tab. The tab's message box sends nothing into that list, whose input row would start a new session (see "The screen is not one the box knows"). | `test_a_remembered_tab_is_focused_while_it_shows_the_session` (the list's title), `nothing_goes_into_claudes_list_of_sessions` (the box) |
| Claude's list of sessions is open | Any | The list claims Claude's spare background process, whose registry file says `"spare": true`; the store leaves it out. | `skips_spare_processes` |
| Another terminal takes the session over | Background, Windows host | The tab shows the conversation with the title `claude (watching)` until you press Enter there or click the row, which takes it back. | `test_a_tab_titled_after_the_transcript_and_a_dropped_connection` (the sidebar side, with a faked title; `attach.ps1` itself: no test) |

### Closing a tab

`stop_when_closed` runs when the terminal of a linked tab or of a dead tab
goes away. It stops a session on an SSH host only while a project in some
window of Zed is connected to that host, and never for a dead tab.
Before anything else it keeps the session when another window shows it or
will: a linked tab there, a tab still waiting in its attach script or
still opening (`still_opening`: the 10 seconds a tab that opened stays in
`opening` against a repeated click don't count, `opened`; before 2026-10-18
they did, and closing the tab or Close Project within 10 seconds of the
open left the idle session running,
`test_a_tab_closed_right_after_it_opened_stops_its_session`), a tab coming
back from last time, or a saved tab waiting for its
project (`shown_elsewhere`; before 2026-10-18 only this window's tabs
counted) (`test_closing_a_tab_or_project_keeps_a_session_another_window_will_show`).

| Kind | What happens | Test |
|---|---|---|
| A terminal | On an SSH host kept by `zed-term` or in its tmux server: as a background session, it ends when nothing runs in front of its shell and no other terminal shows it (`terminal_driver::stop_remote`; `zed-term stop <id> --only-for <installation>` checks both in the keeper: no tab of another Zed installation connected); one that runs a command keeps running, its row stays, and a click shows it again. The same on this machine through `zed-term stop <id> --only-for <installation>` (`terminal_driver::stop_local`). Without either, it ends with its tab. | `terminal_scenarios.py`, `terminal_driver::tests::stop_hands_a_kept_terminal_to_its_keeper` |
| pi under `zed-term` or in its tmux server (SSH host, and this machine where Zed carries `zed-term` for it, since 2026-11-06) | As a background session: stopped when idle and no other terminal shows it (`pi_driver::other_remote_viewers` counts the tabs connected to the keeper, or the server's clients; here the stop script itself counts them, `pi_driver::stop_local`, the host's script run here); a working pi keeps running. pi in its tab (a Mac without `zed-term`, or a host without either) ends with the tab. | No test |
| Background, idle, no background command, local | A session that waits for its wakeup has something left to do, as with a background command, and keeps running (`has_work_left`; before 2026-10-23 it stopped and the wakeup was lost). Stops the session with `claude stop` (the conversation stays; Claude Code keeps the stopped job, which opens again with its model and permission mode, see the Stop button rows), unless another terminal on this Mac shows it (counted up to 4 times, 1 second apart, by the same script as on a host, `remote::count_attached_script`, since 2026-11-06: `claude attach <job>` processes, where the one `zed-term` keeps counts as the tabs connected to it; before, `ps` counted `claude attach` processes only), or the tab's title shows Claude's list of sessions or another session (see the link rules for local sessions). A local tab behind others that still waits in its attach script (`sh`, titled `claude`) counts as showing its session, so its idle session stops on close and with Close Project. After the count of `claude attach` processes here, it checks the same before it stops (`stop_local_if_idle`). | No test |
| Background, idle, no background command, SSH Unix host | The same on the host, unless the tab's title shows something else (see the link rules). There `ps` is checked up to 8 times, 1 second apart, as the closing tab's own `claude attach` can take several seconds to end on a busy host (see the Stop button). Once the host has counted the terminals, it checks again that no tab of the session started opening or shows it in a window meanwhile (`test_a_tab_opening_while_the_host_is_asked_keeps_the_session`). The stop itself checks once more right before its command, after it read the host (`shown_in_any_window` in `remote::stop_session`, `test_a_stop_checks_for_an_opening_tab_right_before_it_stops`), and these checks read every window's sidebar and the saved tabs; when the project chosen to run the commands closed with its window meanwhile, a project of another window connected to the host goes on with the count and the stop (`connected_project_instead`, `test_a_stop_goes_on_through_another_project_on_the_host`; before 2026-10-19 such a stop failed and the session kept running). One that closes while `remote::stop_session` runs still ends that stop. Before stopping it reads the host again: the job must still run this session, idle, with no background command. The stop itself counts the host's `claude attach <job>` once more in the same command (`STOP_UNLESS_SHOWN`). Both counts go through `COUNT_ATTACHED`: the `claude attach <job>` processes, where the one in the job's tmux server (see "The attach scripts") counts as the clients attached to that server, so the last tab of a tmux kept session stops it, and a terminal outside tmux still counts (since 2026-11-05; checked against real tmux on the devbox), and the one `zed-term` keeps as the tabs connected to it (since 2026-11-06). | No test |
| Background, idle, no background command, Windows host | Stops it unless the tab's title shows something else, without counting other terminals, since a Windows host shows a session in one terminal at a time. The same check on the host first. | No test |
| Background, busy or running a background command | Keeps running without a tab. | No test |
| A tab in "watching" mode, on any host | Nothing is stopped: the tab doesn't show the session (`shows_attached_session`), and keeps its link while it watches (`runs_claude_or_preview` counts a local `sh` titled `claude (watching)`). The tab that shows the session closing doesn't stop it while a tab of this Zed watches it, in any window, as that tab keeps its link (`shown_in_any_window`; until 2026-10-27 this row said it stopped, which the end to end scenario `watching_after_other_tab_closed` disproved). A watching tab of another Zed, such as one on another Mac, runs no `claude attach` to count, so there the idle session stops, and the watching tab starts it again on Enter. | `test_a_restored_tab_watches_and_closes_without_a_stop`; end to end `watching_after_other_tab_closed_remote` and `_local` |
| Interactive, any host | The sidebar does nothing; ending the terminal ends Claude, and the conversation is saved. | No test |
| Any kind, in a linked SSH tab or a dead tab whose project left the window while the window's list of projects still has the tab's folder: the project that held the tab is no longer in the window, as when Zed's Reconnect after the host's server exited opens the project anew and removes the old one, or a click replaces a project whose server is gone | Nothing is stopped. The tab goes to the tabs to reopen (`shared.reopen`, with its host, folder and saved workspace), and its session opens again in the project that takes its place, as after a restart. The project's other tabs wait for that project too; the one that was in front of its pane and the one that had the keys come back so, as after a restart (`tabs_in_front` and `tabs_with_keys`, noted at each save of the shown tabs, and set by the release callback also on a waiting entry a click queued; a dropped connection's dialog that has the keys leaves the one that had them; before 2026-10-18 they came back behind the new project's shell, which then got what you typed), but in a project where you clicked a session, that session's tab stays in front with the keys. The project's tabs go one by one, in any order, so each takes its place in the waiting list from where it was among the window's tabs (`tab_ranks`, noted at each save of the shown tabs and kept after its project left, and taken only by the release callback that handles the tab, as after `/clear` an older callback of the same terminal stays; `reopen_ranks` for the waiting tabs of such a project), and they come back in the order they had (before 2026-10-18 they came back in the order their terminals went, often reversed). Records in `tab_ranks`, `tabs_in_front` and `tabs_with_keys` of terminals that left the window without being linked or dead are dropped at the next save. A dead tab (its task ended, and a click on any row moved its link to the dead tabs) goes there too, the same way a dead tab comes back after a restart (`shown_sessions` saves dead tabs too). A project that leaves the window's list of projects, as one you close with the title bar's project picker, counts as closed: its tabs go through the rows above, so the idle background sessions they showed stop. The projects Close Project removes count as closed too, as the project group is removed before their tabs go; `closing_projects` marks the projects while Close Project runs, for the sessions it stops. Before 2026-10-18 every Claude tab of the project was gone after a Reconnect and didn't come back (found on Linux on 2026-10-18). | No test |

### Stop button

The Stop button is the one button a running row shows under the pointer,
when its host is connected in some window of Zed (`stop_under_pointer`,
then `close_session`); the row's right-click menu has Stop too, and so has
`zed claude stop` (both `close_session`). On an SSH host the stop runs
through that window's connection.

| Kind and host | What happens | Test |
|---|---|---|
| A terminal | Asks first when a command runs ("A command runs in this terminal, and stopping the terminal ends it."), then on the host `zed-term stop <id>` hangs up the shell and what runs in front of it (both process groups, SIGKILL after 2 s for what's left, also a command that ignores the hangup) and its tabs close; for an older terminal it ends its tmux server and hangs up its shell (SIGHUP, `kill -9` after 2 s); on this machine a kept one goes through `zed-term stop` too, and one in its own tab gets a hangup, which closes its tab. The row goes. | `terminal_scenarios.py` (both, answering the question) |
| pi, any host | The host's stop script (here the same script, `pi_driver::stop_local`, for a pi `zed-term` keeps; before 2026-11-06 the Stop of such a pi failed, "pi doesn't run in the background on this machine") checks the running file's process, then SIGTERM (pi ends as on `/quit`), `kill -9` after 2 seconds, and ends its tmux server when it has one (under `zed-term` the keeper ends with pi, and closes the session's tabs). With only-if-idle it stops nothing while pi works or more terminals show it. | `pi_scenarios.py` |
| Any, while busy or running a background command | Asks "Stop “<title>”?" first. | No test |
| Any, once you clicked Stop and, where it asks, confirmed | The session counts as stopped at once, and its stop command runs behind that (since 2026-11-22, at the owner's request). The row leaves the list, in every window, and the rows below move up; a pinned session's row stays in its place as a stopped row. The session's tabs close in this window and in the others, with everything the rows below tell of a closed tab (the draft, the links, the saved tabs, the note that keeps a tab or window from starting it again), before the stop command runs. The store leaves the session out of what runs (`ClaudeSessionStore::set_stopping`: `live` and `live_sessions` skip it, and every count, the session switcher, the machine rows, the marks, alerts and sounds read those), so a session that worked when you stopped it doesn't ring or show as finished when `claude stop` ends its turn, and its mark and pop-up go at the click. A stop that fails brings the session back as a running one where its row was, with the notice "Couldn't stop Claude: …"; the note that it was stopped is taken back, so a click on the row opens a tab again, and the tab that closed stays closed. A stop that found nothing to stop (see "Any, SSH host") leaves the list as the host has it, and opens the tab again where the session's job went on to another conversation. After a stop that worked the session stays left out until its files or its host no longer list it, as a session on this machine is listed for 0.06 to 0.42 s after its stop, and for 5 seconds at most (`STOPPED_STILL_LISTED_TRIES`); one still listed then shows again. A stop that is not over 3 seconds after the click (`STOPPING_SHOWS_AFTER`) brings the row back in its place, saying "Stopping…" where its age is, without its buttons, until the stop ends: then the row goes, or is a running session's with the notice of the failure (`ClaudeSessionStore::show_stopping`; the store lists the session again, and `track_status` still leaves it out, so it gets no mark and no alert while it says so). The tab stays closed. A stop takes half a second and never shows it; a session that still ran for the 30 seconds a stop can hang had no row and no tab (a review on 2026-11-22). Once the row is back it stays for at least a second (`STOPPING_SHOWS_FOR`), also when the stop ends before that and the host no longer lists the session (the store keeps the session as it ran when the row came back): a stop of 3.3 s showed the row from 2.90 s to 3.22 s after the click, a flash, and now from 3.03 s to 3.96 s (a second review that day, and `a_click_while_a_slow_stop_runs`). The row's right-click menu has no Stop Session then (`menu_stops`), and `zed claude ls` gives the session's state as `stopping`. A click on the row of a session whose stop is on its way, as on a pinned one's stopped row, one a search shows or one that says "Stopping…", opens nothing and says "Still stopping: click again in a moment" on the row (`open_session`), and `zed claude open` answers with an error; once the stop is over the row is any stopped row. A session that was stopped counts as stopping for half a second more (`STOPPED_SETTLES_FOR`): on an SSH host the terminal keeper of the stopped session (`zed-term`) is still there for about 0.3 s after `claude stop` answered, a tab opened in that time connected to it and went with it 130 ms later, with the session left stopped and nothing said (the keeper's log of a probe on 2026-11-22: "tab … shows it", then "the shell ended with 0"; the build before the stops ran behind the click did the same). The row's note led a second click right into that time: in four of four tries an open repeated until "still stopping" ended made such a tab; with the half second, four of four stayed (`an_open_right_after_the_stop_ended`). Until later on 2026-11-22 such a click opened the session by itself when the stop ended (`open_once_stopped`): after a stop of 3.3 s the tab was made 15 to 27 ms after the stop's end and gone 130 ms later, twice of twice, with the session left stopped and "opened" as the command's answer; and after a stop that hung for 30 s the tab came to the front over the tab the user typed in by then (the same review). Stop on such a row does nothing. The search window has such a session as a stopped one too, as it reads the same list when it opens, and Enter on it does what the click does. The end of a stop goes through the store and the shared state, never through the window with the click: with Stop clicked in a second window that closed 0.25 s later and a stop that failed after 30 s, the session stayed out of the list, and no click or command opened it, until Zed started again (the same review; the notice of the failure then shows in a window that is left). A Stop confirmed in one window after another window's stop of the same session began starts no second stop and leaves the session to that one (`start_stopping` tells which stop has it). A pointer click on the row of the session stopped last from this window does nothing for half a second (`stopped_just_now`), as the second click of a double click on a pinned row's Stop button lands on the row, which shows no button once stopped. `zed claude stop` prints "stopped" when the stop is over. A quit while a stop is on its way doesn't ask, as before. The one tab that stays is that of a session in a terminal of this machine that the sidebar didn't start in the background: Claude restores the terminal as it ends and waits until that is read, so the tab closes once Claude is gone, and shows what it showed at the click until then (`Terminal::hold_screen`, at most 2 seconds, `SCREEN_HOLD_LIMIT`); its row goes at the click too. In a real Zed on 2026-11-22 (`a_claude_typed_into_a_terminal`, a `claude` typed into a terminal of a project on this machine): in a terminal the sidebar keeps with `zed-term`, Claude runs under the keeper, the session's row has no tab of its own, and after the Stop the terminal shows "Resume this session with: claude --resume …" and its prompt, which takes a command; the stop was over after 100 ms. In a terminal that runs Claude itself (the same run without `zed-term`) the tab closed once Claude had ended, 108 ms after the stop began. Measured on a test instance on 2026-11-22 with a real Zed and Claude Code 2.1.330, five clicks on Stop each, a session on the SSH host with its tab in front (`stop_times` in `stop_scenarios.py`, 60 frames a second): the row and the tab were gone 21 to 26 ms after the click at the middle and 31 ms at the most in three runs, and the stop command was over after 294 to 301 ms; with the build before, both went after 328 ms at the middle and 344 ms at the most. With 300 ms of delay on the link each way (`stop_times_slow_link`), where the stop command was over after 4.9 s at the middle and 5.3 s at the most: the tab was gone after 19 ms at the middle and 41 ms at the most, and the row left at the click, came back after 3 seconds saying "Stopping…" and went half a second after the stop was over, 5.4 s after the click at the middle; before, the row stayed for 5.0 s at the middle and 5.4 s at the most and the tab for 3.7 s. (Before the row came back after 3 seconds, on the same day, it was gone after 18 ms and stayed gone.) In the owner's usage record from 2026-11-19 to 2026-11-22, 36 stops on two Macs, the row stayed with "Stopping…" for 0.52 to 0.56 s at the middle and for 2.7 and 4.6 s at the most, and no stop failed. What the order before was for: a tab that showed another session or Claude's list at the Stop stays, and its title is still read before anything else; a tab that went on to another session while the stop ran can no longer be there, as the tab is closed by then; the lines `claude attach` prints as its session ends are never drawn, as the tab is gone; a stop that hangs leaves no row or tab waiting. Before 2026-11-22: The row says "Stopping…" in place of its age and its buttons until it leaves the list, or, pinned, is a stopped row there, or the stop failed (`stopping`, since 2026-11-13; before, the row stayed as it was for the seconds a stop on an SSH host takes). A session on this machine leaves the list a moment after its stop is over, once Claude's files tell (0.06 to 0.42 s in the usage record); until 2026-11-19 the row showed its Stop button again for that moment. The session's tab shows what it showed at the click until it closes (`Terminal::hold_screen`, since 2026-11-19; the hold is taken once you confirmed, for the tab the stop will close and for the session's linked tabs in other windows, which close with it, and goes when the stop is over, also when it failed or found nothing to stop, or after 2 seconds when the stop takes longer (`SCREEN_HOLD_LIMIT`; the terminal ends the hold itself and draws again), and the tab then shows what its program printed meanwhile). Until later on 2026-11-19 only the tab of the window with the click was held, so a tab of the session in another window still showed those lines before it closed, and the hold had no limit: a stop that took long left the tab with the picture of the click for as long, up to 30 s on an SSH host and without an end when `claude stop` hung on this machine, while the session still ran and took what you sent it. Before, the tab of a session on an SSH host showed the last words of `claude attach` for about 0.1 s before it closed: "Resume this session with: claude --dangerously-skip-permissions --resume …", some mouse reports echoed as text, then "Session … has exited.", from about 210 ms to 340 ms after the click in each of 10 stops on a test instance, as the tab closes only once the host was read again after `claude stop`. Now the tab's picture first changed when the tab closed, 272 to 334 ms after the click, in each of 10 stops there, as on this machine. | `test_stop_closes_the_row_and_the_tab_before_the_host_answers` (also the usage record and a session still listed after its stop), `test_stop_closes_a_tab_in_another_window_at_once`, `test_a_stop_that_fails_brings_the_row_back`, `test_a_click_on_a_session_being_stopped_only_says_so`, `test_a_stop_that_takes_long_says_stopping_on_its_row` (a stop here that never answers: the row after 3 s, its menu and `zed claude ls`, no alert, the click, Stop again, the 30 s), `test_a_row_that_says_stopping_stays_for_a_second`, `test_a_stop_ends_without_the_window_it_was_clicked_in`, `test_a_stop_confirmed_after_another_window_began_leaves_it_to_that_one` (both with two windows), `test_stop_leaves_a_pinned_row_in_its_place` (also the double click), `test_a_session_being_stopped_doesnt_alert`, `test_stop_of_a_session_in_a_terminal_here_waits_for_its_end`, `test_the_search_window_has_a_session_being_stopped_as_the_list_does`, `test_stop_checks_what_the_host_runs`, `test_stop_opens_the_tab_again_when_its_job_went_on_to_another_conversation`, `test_stop_leaves_a_tab_that_went_on_to_another_session`, `terminal::tests::test_a_held_screen_shows_what_it_showed`; end to end `stop_scenarios.py` (fifteen scenarios, Claude Code 2.1.330; `a_stop_in_a_window_that_closes`, `a_local_stop_that_never_answers`, `a_click_while_a_slow_stop_runs`, `an_open_right_after_the_stop_ended` and `the_tab_after_clear_comes_back_behind` are the reviews' cases) |
| Any, by a click on its row's Stop button within half a second after the row of a session stopped from this window left the list | Shows "Click Stop again to stop this session too": the rows below move up as the row goes, and the second click of a double click, which macOS gives half a second, or a click already on its way would stop the session that came under the pointer. The time (`STOP_CLICK_GUARD`) counts from when the row leaves the list (`last_stop`), which since 2026-11-22 is the Stop click itself, or your answer where the sidebar asks first; from 2026-11-19 until then it was when the store no longer had the session running (`note_stopped_rows_that_went`): on an SSH host a moment before the stop was over, as the stop reads the host again (0.3 s in the usage record), and on this machine after it, once Claude's files told. A stop whose prompt you cancelled moves no row and holds no click back; one that hangs or fails later holds clicks back for the half second after its click, as its row went then. Only a click by where the pointer is counts (`stop_under_pointer`): Stop in the right-click menu and `zed claude stop` name their session, and stop it at any time. Until 2026-11-18 the time was 1.5 seconds, counted from the click and again from the end of the stop, about 2 seconds in all with a stop of half a second, while this table said it counted from the first click: of the 16 Stop clicks that followed another within 6 seconds from 2026-11-13 to 2026-11-16, 4 were held back, 0.4 to 1.3 seconds after the row before had gone (on the MacBook Pro on 2026-11-16 at 23:04:18 and 23:04:23, while the user stopped five sessions in 12 seconds), and each was meant: the user clicked the same session again 2.4 to 3.4 seconds later. Three of those four now count at once; the one on the Mac mini on 2026-11-15 at 17:27:10 came 0.44 seconds after the row went, inside the half second, and is still held back. From 2026-11-18 to 2026-11-19 the time counted from the end of the stop, the check was in `close_session`, and a click also counted while a stop still ran whose session the list no longer had. That had three flaws. A session on this machine leaves the list after its stop is over (0.06 to 0.42 s later in the four stops of local sessions with a tab in the usage record, as on the Mac mini on 2026-11-15 at 19:08:59, 0.50 s and 0.92 s after the click), so its row moved up with part of the half second gone, or all of it. A stop that hung, up to 30 s on an SSH host and without an end on this machine, held every Stop click in the window back for as long. And `zed claude stop` was held back too, and waited 30 s for a stop that never began: of 16 in a row on a test instance on 2026-11-18, each second one ended with "still runs after 30s" (0.3 s and 30.0 s in turn; 8 of 8 worked with 1.8 s between them). A session that is stopping has no row to click Stop on, or, pinned, a stopped row without the button, or, three seconds into its stop, a row that says "Stopping…" without it. | `test_stop_right_after_a_row_went_asks_again` (also a stop by its id right after), `test_a_stop_click_is_held_back_from_when_the_row_went` (the half second from the click, with a stop that hangs); end to end `three_quick_clicks` in `stop_scenarios.py` |
| Interactive, local | SIGTERM, up to 3 seconds of waiting, then SIGKILL. Closes the tab that runs the pid once Claude is gone; the row goes at the click. | No test |
| Background, local | `claude stop`, which gets 30 seconds as on an SSH host (`LOCAL_STOP_LIMIT`, since 2026-11-22; given up on, it is killed, and the stop has failed: "Couldn't stop Claude: no answer in 30 seconds"). Until then it had no limit, and one frozen for 100 s in a review left the session out of the list for as long. Claude Code keeps the stopped job with the options the session ran with (`respawnFlags` in `~/.claude/jobs/<job>/state.json`: its model, as `/model` changed it, and its permission mode), and opening the session again runs `claude attach <job>` (the attach script's `stopped`, the preview's job branch), which starts the job with them; the stopped job shows in Claude's own list of sessions (`claude agents`, under "Completed") until you delete it there (Ctrl+X) or with `claude rm`. Before 2026-10-23 the sidebar also ran `claude rm`, which removed the job, and the session came back with the default model (checked with 2.1.309: a session on haiku stopped and opened again runs haiku). Closes the linked tab. Closes the session's linked and dead tabs in the other windows too, as a tab behind others there would still start it once you switch to it. A linked tab whose title showed another session or Claude's list of sessions when you pressed Stop, as after /exit and a pick there, stays open, unlinked, as stopping this session doesn't end it. The titles are read at the Stop, before the session counts as stopped, and the tabs close right then, before the stop command runs (since 2026-11-22; before, they closed once the stop was over, and a tab that had gone on to another session while the stop ran stayed too) (`test_stop_leaves_a_tab_that_went_on_to_another_session`). Each closed tab's box saves what you changed in it as the session's draft at once (`close_tab_keeping_draft`, `ClaudeInput::hand_over_draft`), as a new tab of the session can read the draft before this tab is gone, and the tab is noted in `closing_tabs`, where its box finds the session if it changes again before it goes; an unchanged box saves nothing, so it doesn't delete or replace the newer draft another window's box of the session saved (before, every closed box was saved), and the other windows save their shown tabs at once, so a quit right after doesn't bring the tab back. A tab of the session that is still opening, here or in another window, doesn't start it again: the stop is noted (`SharedState::stopped`), every window drops the session from the tabs it is reopening (`restoring`), and the open gives up without a notice, unless you typed into it, as then the text goes to the clipboard and the notice says so and isn't queued to open again, also when its project isn't connected then (`test_a_tab_still_opening_doesnt_start_a_session_stopped_meanwhile`). | No test |
| Any, with a dead tab (its connection dropped) | Closes the dead tab too. | No test |
| Any, SSH host | Reads which sessions run on the host first, and shows that list at once. When the host doesn't run the session any more, or its job now shows another conversation after `/clear`, nothing is stopped and no notice shows, and the list shows what the host runs. The linked tab closed at the click (since 2026-11-22), unless its title named another running session then; before, it stayed open, since it can show the other conversation. Where the host's answer tells that the job runs another conversation, the tab of this window that closed opens again for it, behind the tab that is in front by then and without the keys, as a tab from last time (`reopen_session` once `stop_remote` said that nothing was stopped), as its Claude goes on. For some hours of 2026-11-22 it came to the front with the keys: over a link with 150 ms of delay each way it came 0.9 s after the click, while a message was typed into the box of the tab that had come forward, and all but the message's first letter went to the cleared conversation, twice of twice (a second review; now the whole message is the other tab's, `the_tab_after_clear_comes_back_behind`). The list is behind for a moment after `/clear`: in a real Zed on 2026-11-22 a click on Stop 0.4 s after `/clear` was sent met the old row while the host ran the new conversation, and one 0.1 to 0.3 s after it still stopped the session before it had cleared; the list had the new conversation 0.6 s after. With the build before, the tab stayed with the new conversation; with the tabs closing at the click and nothing more, the new conversation ran on without a tab, under a row "New session"; now the tab closed at the click and was linked to the new conversation 117 ms later (`a_tab_after_clear`). Text in the tab's box at the click stays the draft of the conversation before `/clear`, and a tab of the session in another window stays closed (see [Known gaps](#known-gaps)). A session the host no longer runs at all, as one that another Mac just stopped, has no tab to keep: its tab ended with it with the build before as well. | `test_stop_checks_what_the_host_runs`, `test_stop_opens_the_tab_again_when_its_job_went_on_to_another_conversation` (also behind the tab in front); end to end `a_tab_after_clear` and `the_tab_after_clear_comes_back_behind` in `stop_scenarios.py` |
| Background, SSH host | `claude stop` on the host, which keeps the stopped job as here (`attach.ps1`'s `Get-StoppedJob` on Windows hosts, where it is not checked yet; before 2026-10-23 also `claude rm`, see the local row). On a host other than Windows the same command first leaves a file that says the sidebar stopped the job, `~/.cache/zed-claude/stopped/<job>` (`remote::STOP_MARKED`, since 2026-11-17; the stop of an idle session whose tab closed leaves it too, and so does the stop on this machine, `mark_stopped`), which keeps the session stopped for the tabs of every Mac until you click its row (see "SSH connection drops"); `claude stop` gives up after 30 seconds, as `claude` can take a while to start on a host that just booted. Then it waits up to 2 seconds until the host no longer lists it (`claude agents --json` leaves out stopped jobs); an error if it still runs. Closes the linked tab. Closes the session's linked and dead tabs in the other windows too, as a tab behind others there would still start it once you switch to it. A linked tab whose title showed another session or Claude's list of sessions when you pressed Stop, as after /exit and a pick there, stays open, unlinked, as stopping this session doesn't end it. The titles are read at the Stop, before the session counts as stopped, and the tabs close right then, before the stop command runs (since 2026-11-22; before, they closed once the stop was over, and a tab that had gone on to another session while the stop ran stayed too) (`test_stop_leaves_a_tab_that_went_on_to_another_session`). Each closed tab's box saves what you changed in it as the session's draft at once (`close_tab_keeping_draft`, `ClaudeInput::hand_over_draft`), as a new tab of the session can read the draft before this tab is gone, and the tab is noted in `closing_tabs`, where its box finds the session if it changes again before it goes; an unchanged box saves nothing, so it doesn't delete or replace the newer draft another window's box of the session saved (before, every closed box was saved), and the other windows save their shown tabs at once, so a quit right after doesn't bring the tab back. A tab of the session that is still opening, here or in another window, doesn't start it again: the stop is noted (`SharedState::stopped`), every window drops the session from the tabs it is reopening (`restoring`), and the open gives up without a notice, unless you typed into it, as then the text goes to the clipboard and the notice says so and isn't queued to open again, also when its project isn't connected then (`test_a_tab_still_opening_doesnt_start_a_session_stopped_meanwhile`). | `test_closing_a_project_stops_its_sessions_once_it_closes` (the commands) |
| Interactive, SSH Unix host | `kill <pid>`, waits up to 2 seconds, then `kill -9`. Closes the linked tab, if any. | No test |
| Any, with a saved tab waiting for its project to open (after a restart) | Once stopped, the session leaves the saved tabs, so opening the project doesn't start it again. | No test |
| Interactive, SSH Windows host | `taskkill /PID <pid> /T /F`, then waits up to 2 seconds until the host no longer lists it; an error if it still runs. Closes the linked tab, if any. | No test |
| SSH, no window of Zed connected to the host | Notice "Zed is not connected to <host>". | No test |
| A stop fails | Notice "Couldn't stop Claude: <error>", for pi "Couldn't stop pi: <error>" and for a terminal "Couldn't stop the terminal: <error>" (`notice_name`, since 2026-11-18; before, every one said "Claude"). | No test |

### Close Project

The X on a project header shows while the project is open in this window
(`close_project`). The folder stays listed with its sessions. Close Project
removes the project group before the project's tabs go, so their release
callback sees the folder is no longer in the window, and the tabs close as
tabs you close do, without going to the tabs to reopen (see
[Closing a tab](#closing-a-tab)); `closing_projects` marks the projects
while Close Project runs, for the sessions it stops, and the mark goes
once it has finished, after those sessions stopped, or at once when the
project stays.

| Kind | What happens | Test |
|---|---|---|
| Interactive, busy or running a background command, in the project's terminals | Asks first ("Closing this project interrupts …"). Here the session is found by pid; on an SSH host by its linked tab or by a tab Claude titled after it (`busy_remote_sessions`). A session in tmux keeps running and isn't asked about. | `test_an_interactive_ssh_tab_keeps_its_link` (the SSH list) |
| Background, idle, in a linked tab of the project | Stopped after the project has closed, unless another window shows it or will (a tab there, also one still waiting in its attach script, still opening (not in the 10 seconds after it opened), or coming back from last time, or a saved tab waiting for its project: `shown_elsewhere`, `test_closing_a_tab_or_project_keeps_a_session_another_window_will_show`), or another terminal shows it, counted for each session right before it stops, after the prompt to save, as one can attach meanwhile, also while an earlier session of the project stops (`ps`, once, without the retries a closed tab's own `claude attach` needs); the project's own tab counts as one of those terminals only while its task runs this session's `claude attach` (`runs_claude_attach`, `shows_attached_session`), not while its attach script still waits for a size, nor once it shows Claude's list or another session (`tab_shows_other_on`), so another Mac's only client keeps the session (`test_closing_a_project_keeps_a_session_another_terminal_shows`, `test_closing_a_project_doesnt_count_a_tab_on_claudes_list`). A tab whose attach script just started `claude attach`, before Claude gave its own title, counts as none, so Close Project leaves the session; with the host's list gone with its last project, the project's tab counts as one of the clients only while its title names this session or is "✳ Claude Code", which Claude shows until it names the session (`test_closing_the_last_project_stops_a_session_not_named_yet`; before 2026-10-18 such a tab counted as none and the session kept running), as other sessions' names are unknown then and a tab gone on to another session would hide another Mac's client; once the tab goes with the project and its `claude attach` ends, its release stops the session as when a tab closes, if no other terminal shows it and a project still connects to the host. When the stop leaves the session, as the host counted another terminal, or fails, the tab Close Project unlinked is linked to the session again (`relink`), unless a tab of the session opened meanwhile and has the link, so its release decides then (`test_a_stop_that_didnt_stop_links_back_only_its_own_tab`; before 2026-10-18 the tab stayed unlinked and nothing stopped the session, and before 2026-10-19 the first closing tab of the session got the link, possibly a dead one, also over a tab opened meanwhile). When the project was the last one reading the host's list of running sessions, that list goes with it; the session is then checked and stopped over the closed project's connection, which Close Project keeps until the sessions stopped (`test_closing_the_last_project_on_a_host_stops_its_sessions`). On an SSH host the stop goes over the closed project's connection and happens only when the host still runs it under the same job, idle, with no background command; the command that stops it counts the host's `claude attach <job>` processes itself and leaves the session when there are more than the project's own tab (`STOP_UNLESS_SHOWN`), as another Mac can attach while the host is read (on a Windows host, which shows a session in one terminal at a time, a plain `claude stop`). Cancelling Zed's prompt to save files keeps the project and its sessions. Each tab's box saves what you changed in it as its session's draft, as it closes with the project after the idle sessions stopped (`unlink_keeping_draft`). Before it stops a local background session it checks once more that no window opens or shows it (`shown_in_any_window`), as `stop_local_if_idle` does; then the stop counts as not done and the tab is linked back (`relink`). | `test_closing_a_project_stops_its_sessions_once_it_closes` |
| Background, busy | Keeps running. | No test |
| Background, waiting for its wakeup | Keeps running, as a busy one (`has_work_left`). An interactive session that waits for one counts as busy in the prompt. | `test_turn_end_outcomes` (`has_work_left`) |

### Closing the window, quitting and starting Zed

| Event | What happens | Test |
|---|---|---|
| Close the window or quit Zed | `confirm_close` asks first about the same busy interactive sessions as Close Project, for the window's terminals. It runs while the window is being updated, so it finds the sidebars through the shared state. | No test |
| Close one window without quitting | Its tabs close, and its tabs and the tabs still waiting for a project of it leave the tabs to reopen; their idle background sessions that no other window shows or will show stop as when their tabs close, from another window, or from this one when it was the last, for local sessions (see "Zed crashes or is killed"). | No test |
| Zed crashes or is killed | The unseen marks are saved every 2 seconds when they changed (`SharedState::save_unseen`). The tabs to reopen are saved also while they change (every 2 seconds, which covers the tab in front and the one with the keys; every store change; and when a tab opens or closes, also a preview's, `save_shown_tabs`), so the tabs come back as after a quit; nothing is stopped. A tab from last time that is still opening counts as shown until it opened (`restoring`), so a crash or quit meanwhile doesn't lose it. A tab from last time that opened stays in `restoring` 10 s more; closed within them (no longer linked), it isn't saved as shown, while one still open counts from there until its tab shows the session, as a local tab whose attach script doesn't run Claude yet (before 2026-10-19 for a while such a tab wasn't saved, and a quit in those seconds lost it) (`test_a_restored_tab_closed_right_after_it_opened_isnt_saved`; before 2026-10-19 a quit then brought it back after the restart). A window you close while Zed keeps running takes its tabs out of that list, as Zed doesn't bring the window back either (`SharedState::save_reopen_tabs`), also the ones still waiting for a project of it, as for a project group it hadn't opened since the restart (`window_workspaces`, the saved workspaces of its projects and groups noted at each save of the shown tabs); their idle background sessions stop as when their tabs close, from another window, which counts the terminals showing them, unless a window still shows or will show them: in a linked tab, also one waiting in its attach script, a dead tab, or a tab opening or coming back (`sidebar_shows`). When it was the last window, as Zed keeps running without one on macOS, the local ones stop from there; those on SSH hosts keep running, as no project is connected to their host then (`test_a_window_you_close_takes_its_waiting_tabs`). | No test; checked end to end |
| Quit Zed | Saves the session, host and folder of every linked tab, also one dragged out of the terminal panel, whose attach script still runs or whose connection dropped (SSH), whose attach script still runs (a Claude session of this machine, whose tab runs it as its program since 2026-11-19), or whose program is still the preview, or pi or its start script in the tab's shell (the other tabs of this machine), into `reopen_tabs` (`remember_tabs_on_quit`), together with the saved tabs whose project wasn't opened since, and the tabs from last time that are still opening (`restoring`). A saved tab still waiting for its project, of a Claude session on this machine that no longer runs, is left out (since 2026-11-16, once the first scan of this machine is in): it would come back as a preview, and after one run of Zed without its project it goes, where before it stayed for any number of restarts and its preview showed up with the project weeks later. Each entry records the saved workspace of its window (`workspace`, Zed's `WorkspaceId`), as two windows can show the same folder, and a session shown in two windows has an entry for each (`ReopenTab::is_same_tab`). Zed's quit leaves the keys where they were (`prepare_window_to_close` activates the window's workspace again only when another one became active), so the tab that has them is saved as such, and the session saves the order the windows had before each came to the front for its prompts (`prepare_windows_to_quit`, `AppSession::keep_window_stack`; on macOS a window comes to the front only a moment after it is asked to, so the order read at quit was the order they were prepared in), so that the window in front comes back in front; the windows also get that order back before Zed quits, so the one in front has the keys. Background sessions keep running when Zed quits, also idle local ones: the tabs are saved and come back after the restart, attached to the same sessions (before 2026-10-19 an idle local background session with no command running stopped at quit, unless another terminal attached to it). Interactive sessions end with their terminal, on an SSH host with their `ssh`. The terminal panel saves no pane that held only such tabs, so no empty pane comes back holding a new shell. It saves the unseen marks too, and when it quit (`left_at`). | `test_tabs_come_back_after_zed_restarts` (it calls `shown_sessions` directly), `test_tabs_waiting_for_their_project_are_kept_at_quit` |
| Zed starts again | A tab of a terminal or of pi on this machine comes back once the first scan of its agent's files is in (`ClaudeSessionStore::has_scanned_local`, since 2026-11-13): Claude's scan comes first and the store counts as loaded with it, so before, such a tab was taken off the list of tabs to reopen while its session wasn't known yet, and a terminal kept on this machine had no tab after a restart (`empty_project` in `panel_scenarios.py`). The unseen marks come back. A mark of a session on this machine goes once the first scan doesn't find the session running; one on an SSH host stays until that host's list came in once (`mark_stays`). The quit time is read and cleared at once (`SharedState::global`), so after a crash, with none saved, nothing more is marked; a background session first seen since the start whose job file was written after the quit, with a turn that finished, asks or failed, gets its mark, with no sound or pop-up (`mark_turns_that_ended_while_closed`, `mark_for_turn_while_closed`, `test_turns_that_ended_while_zed_was_closed_get_a_mark`, `test_marks_survive_a_restart`). The tests share one data folder, so they load no marks. As each project gets a workspace again (SSH projects: connected and their host read), reopens each saved session in a new tab of that project without switching to it. A tab from last time starts no session (since 2026-11-16): for a Claude session on an SSH host that the host's list shows as not running no tab opens (`reopen_session`; the tabs come back once the host was read), and the session stays as it is, in the list, until you click it. The tab of one that runs gets the attach script with `open <id> reopen` (`attach.sh`, `attach.ps1`), which attaches to a session that runs and otherwise ends with 0, so the tab of one that ended since the list was read closes. Whether a session runs is the host's own answer, as the saved tab only says where it was shown. On 2026-11-16 the saved tab of a session last used on 2026-10-31 came back on the Mac mini as a click on its project's "+" opened the project, and `claude attach` started the session again (its job had no process since), so a session nobody clicked showed as running; seven more saved tabs of sessions that no longer ran waited there the same way. Before, the script left only a session that `claude stop` ended as it was (since 2026-11-07, when a session stopped on the MacBook started again each time the Mac mini's Zed started with its tab from before, started six times since 2026-11-01), and started every other one. Claude Code's job state can't tell a session it let go after its turn from one a reboot ended (both keep the state of their last turn, with no process), so a tab from last time starts neither. A tab this run of Zed showed, put back as its project's server went away or its connection dropped (`queue_reopen`, the tabs of a project a click replaces; `SharedState::cut_off`, not saved), runs `open <id> back` instead, which starts the session again unless Stop ended it, as after the host's daily reboot (see "SSH connection drops"). Zellij, which keeps sessions running in the same way, attaches to a running session and lists an exited one until the user picks it. A local session that doesn't run reopens as its preview, which starts nothing. A tab goes back to the project whose saved workspace has the tab's `workspace`, and never to an SSH project whose connection is gone, such as a stale one kept next to the project taking its place (as with unsaved changes). A project group you switch to after a restart opens with the saved workspace it had in that window (see "Several windows and Macs"), so its tabs come back there. It opens in any window that has its folder instead, without coming forward or taking the keys, as you work in that window already (before 2026-10-18 such a tab came forward and took what you typed there), only once all of these hold: Zed has finished bringing back the windows of the last session (`workspace::session_restored`, which `restore_or_create_workspace` in `crates/zed/src/main.rs` sets when it ends, also when it fails; as the last session's windows don't come back for folders or links to open, `main` sets it at once when Zed starts with any request other than the CLI's or a focus request (also zed:// links such as extensions or settings, which before 2026-10-18 left it unset for the whole run), the CLI's requests that open folders or links set it too (the link branch in `handle_cli_connection` and `open_workspaces` in `crates/zed/src/zed/open_listener.rs`), unless the last session's windows are coming back already (`mark_session_restoring` at the start of `restore_or_create_workspace`, `mark_session_restored_unless_restoring`), as when a `zed <folder>` that starts Zed on macOS arrives once the first of them is back; that restore marks it when it ends (before 2026-10-18 such a request ended the protection while the other windows were still coming back), while `zed` without folders brings the windows back and sets it once they are); 60 seconds have passed since the last window opened or a project was added to a window (`WINDOWS_RESTORED`, `SharedState::started`, as the windows come back one after another, each once its host connected); no window shows that workspace (`workspace_is_open`); and no window has the tab's folder among its projects without having it open (`folder_comes_back_in_a_window`), as that window brings the project back, by itself behind the project in front (see the next row) or when you switch to it. A window that shows the session already takes such a tab without opening a second one. A tab whose session is still opening (`opening`), as one a click opened a moment ago whose project then went, stays in the saved tabs until it has opened. An SSH tab whose session the store doesn't have waits until the host listed the folder since the project connected (`has_listed_folder`, `set_folder_listed`), as until then the folder shows the list cached last time, which may not have a session started just before Zed quit (before 2026-10-18 such a tab was dropped). Each sidebar also looks at the saved tabs once right after it is created, as a window can come with its project open and nothing in the store changing after, as for a local folder whose sessions are idle, and every 2 seconds, so a tab whose window didn't come back opens in another window after those 60 seconds also when nothing in the store changes then. A tab from last time whose start fails while this window has no project of its folder that is connected without a missed heartbeat, as when the connection dropped meanwhile, goes back to the saved tabs and opens once the project is back. A tab from last time whose start fails while its project isn't connected waits until the project is connected again, also past a missed heartbeat, rather than trying every 2 seconds (`retry_when_connected`); Stop, a removed folder and a withdrawn replacement clear it too. The tabs open in the order they had (each goes before the tabs from last time that came after it in the saved list, `keep_front_tab`; each reopened session gets the next number after the highest so far in `reopen_order`, also when the same sessions reopen a second time) (the tab that was in front of its pane at quit is in front again; the tab that had the keys at quit gets them back and comes forward, also from the center pane Zed focused while it restored the window and when the tabs of two panes come back in one; the tab that was in front without the keys takes them when nothing has them, as when the project's center pane, where Zed puts them, shows no tab (`center_holds_nothing`, since 2026-11-13: before, the plain shell Zed's panel started with every restart had the keys and passed them on as it went behind the tab, which `restart_after_quit` relied on); once you open a session yourself, its tab stays in front and keeps the keys in that project (`clicked_workspaces`; while the clicked tab's project isn't known yet, in every project, `opened_by_click`); tabs from last time of a project that comes back later still bring their own tab in front and the keys; each terminal panel keeps its own tab from last time in front (`front_at_quit`, per panel; it counts only while the tabs from last time open and is cleared once none is opening, so a tab that reopens much later doesn't pull it back over the tab you chose since), so a project that comes back later, when you switch to it, has that tab in front again, where before 2026-10-18 the tab of another project that had the keys put it behind the shell): background sessions attach, local sessions that ended open a preview, SSH sessions that ended stay as they are and their tab closes (one this run showed resumes in the background, see above), and interactive sessions that run elsewhere are skipped; a tab that reopens behind another one waits in its attach script until you switch to it, so its session attaches or resumes then, at the tab's own size. Zed brings back a workspace only for the project that was active at quit; the window's other projects load behind it when a tab of theirs comes back (since 2026-11-19, see the next row), and the tabs of the ones that don't load reopen when you switch to them, also much later or after more restarts. A folder you remove from this window's list of projects, as with the title bar picker's ×, takes its waiting tabs along once Zed has brought the windows back (`session_restored`), unless another window has the folder in its list (`drop_tabs_of_removed_folders`, at every event of the window's projects and every 2 seconds); the idle background sessions with no background command those tabs would show stop as when their tabs close (`stop_if_idle`), unless a tab, an opening tab or another saved tab, in any window, still shows them; on an SSH host only while a project in some window is connected to it. The sidebar notes the window's folders when it is created, at every event of the window's projects and every 2 seconds (`group_folders_before`), as the restore brings a window's other projects back without an event; and the restore of a window's project groups tells it (`restore_project_groups` sends `ProjectGroupsChanged` when the groups changed), so a group removed right after the restore is seen too (`test_restored_project_groups_are_told`), and so is the first removal of a restored project (before 2026-10-18 it wasn't). A removal (`removed_folders`) waits while windows still come back after a restart, and while a project of the folder is still in the window, as while it asks whether to save its files: Cancel keeps the project and its tabs, and nothing stops. The dropped tabs are saved at once. A folder that is still among a project's folders, as after "Add Folder to Project", isn't removed (before 2026-10-18 its waiting tabs were dropped and its idle sessions stopped) (`test_a_folder_added_to_a_project_doesnt_remove_its_first`). Before 2026-10-18 a project removed before it came back kept its tabs waiting, and opening the folder later brought them back. A session shown in two windows comes back in both, as the saved and waiting tabs count as the same tab only with the same session and saved workspace (`ReopenTab::is_same_tab`, also when a tab goes back to the waiting list); before 2026-10-18 it came back once, in the window that quit first, so the window in front could lose the tab that had the keys and what you typed went into its shell. This holds for local folders too, as two windows of one local folder each have a saved workspace of their own since 2026-10-18 (see "Several windows and Macs"). The project Zed brings back itself keeps the shell its terminal panel starts for `terminal.starts_open` next to the reopened tabs; a project that a click on a row opens closes it (see the click table). Zed itself does not restore these tabs: local session tabs are marked not restorable, and SSH tabs are tasks. | `test_tabs_come_back_after_zed_restarts` (running SSH background sessions only; it sets the saved list directly), `test_only_a_tab_this_run_showed_starts_its_session_again`, `tests::attach_script::a_tab_from_last_time_starts_no_session`, `ended_session_tab_starts_nothing` and `project_opened_later_starts_nothing` in `~/e2e-sb/scenarios/reconnect_scenarios.py` (both failed with the build before: the tabs from last time started their sessions), `test_removing_a_folder_that_did_not_come_back_stops_its_sessions` (it restores the group through `restore_project_groups` and removes it with `remove_project_group`) |
| A project of the window that was behind at quit, with a tab from last time that comes back (since 2026-11-19) | Once Zed has brought the windows back (`session_restored`), the sidebar loads the project behind the project in front, and `reopen_tabs` brings its tabs back as in the row above (`load_waiting_projects`, looked at every 2 seconds and again as each load ends). Until 2026-11-19 such a project loaded at the first click on one of its sessions, and the click waited for it. On the Mac mini that morning Zed started at 06:19:29 and 8 of 37 saved tabs came back, those of the project in front; the owner's first clicks at 07:37:15 and 07:39:35 on sessions of two other devbox projects took 0.90 s and 0.91 s to Claude's input row, 571 and 449 ms of it for the project (`tab-open-steps`), and in the six days before, 40% of the first opens of a session waited for their project, about 1 s in the median and up to 19.9 s. The owner asked why the sessions that were open aren't loaded ahead. One project loads at a time in each window, the one whose waiting session was used last first (`next_waiting_project`, by the sessions' `modified`), as each SSH project starts a server of its own on its host and each tab an `ssh`. Only a project with a tab that comes back loads: on an SSH host a session the host's list shows as running, so the load waits until the host was read; on this machine a session the first scan of its agent knows. A project whose saved sessions all ended would load for nothing, as their tabs open nothing (the row above), and by the rule for a terminal panel that opens without a terminal its panel would get one. A waiting tab counts for its own window only: one whose saved workspace another window keeps, for a project it shows or for one of its list it hasn't opened since the restart, comes back in that window (`saved_in_another_window`). In the first version every window whose list had the tab's folder loaded it, for no tab of its own: one more project, and on an SSH host one more server (found by review on 2026-11-19, the day it was written). An SSH project loads only over a connection to its host that already runs (`remote::has_active_connection`, `remote_connection::connect_reusing_pool`), which shows no dialog and asks for nothing. A host without one, as when the window's project in front is on this machine, stays for the click, which shows Zed's connection dialog as before; once that connected, the host's other projects load. A load that fails leaves a line in Zed's log ("couldn't load … behind the project in front") and the next project's turn comes; each folder is tried once in a run of Zed (`waiting_projects_loaded`), and one that didn't load stays for the click. So does a load that takes more than 60 s (`WAITING_PROJECT_LOAD_TIMEOUT`) while its project isn't in the window: it is dropped, which ends it and leaves nothing behind (`load_behind_in_time`). Once the project is in the window its load goes on to its end, and the next project waits for it. In the first version the 60 s ended it then too: Zed adds a project to the window before it brings back the project's saved panes and editors (`open_remote_project_inner`), so a connection that hung in between would have left the project restored halfway, its next save would have written that over the saved layout, and a click would have used the project as it was (found by review on 2026-11-19, not seen). A folder on this machine that isn't there, as on a drive that is away, isn't opened. A click on a session of the folder that is loading waits for the load, as it does for another click's open (`claim_folder_open`), and then switches to the project. Nothing comes forward. The project joins the window without being activated (`OpenMode::Add`; `MultiWorkspace::find_or_create_workspace` passes it on for an SSH project since 2026-11-19, where `open_remote_project_inner` activated the project and the window whatever the mode), and the keys stay where they are. Zed gives a new project the keys as it is made and again for each saved pane and item that comes back, and nothing of a project behind is drawn, so the keys went nowhere: in the first GUI run of this, 62 characters typed while four projects loaded were all lost. So the two places that open a project behind put the keys back where they were once the project is set up (`Workspace::new` and Zed's `initialize_workspace` each take them; `window.defer` runs after both, before a frame is drawn or a key handled), the steps that bring the saved panes back leave them when the project isn't the one in front (`Workspace::focus_if_shown` in `add_pane`, `force_remove_pane` and `load_workspace`; `SerializedPane::deserialize_to`), and when the window's focus is lost only the project in front takes it (`on_focus_lost` in `Workspace::new`; before, every project of the window did, and the pane of the last one made got the keys). The tabs come back as when their project loaded at a click: with `open <id> reopen`, which starts nothing, behind the project in front, without taking a session from another Mac. The usage record has `project-loaded-behind` for each load. Measured on a test instance on 2026-11-19 (Linux; the SSH host is the instance itself; 5 starts with each build, medians) at the size of that morning's start, 8 SSH projects and 3 on this machine with 37 saved tabs. Before, the 4 tabs of the project in front were back 0.8 s after the start and the other 33 waited for a click. Now those 4 are back after 0.8 s as before, the first project behind begins to load 2.2 s after the start (the sidebar's look every 2 seconds), a project on this machine takes 4 to 54 ms and one on the host 88 to 178 ms (medians 20 and 123 ms in 10 starts), and all 37 tabs are back 3.1 to 3.3 s after the start. A minute after the start Zed holds 560 MB where it held 411 MB, its servers on the host 976 MB in 35 processes where they held 128 MB in 5 (about 121 MB for each SSH project), and the tabs' `ssh` clients 265 MB in 37 processes where 7 held 51 MB. Zed's CPU time in that minute went from 17 s to 22 s (16 to 27 s in the starts before, 22 to 31 s after; the instance draws without a GPU, which is most of it), and that of its servers on the host from 0.4 s to 2.7 s. A click (`zed claude open`) on a session of an SSH project that was behind showed its screen about 45 ms later (29 to 59 ms in 10 clicks), where it took 204 ms (180 to 223 ms in 5) while the project had to load, and one of a project on this machine about 40 ms later (29 to 51 ms), where it took 148 ms (137 to 157 ms); a tab of the project in front shows after about 40 ms (28 to 56 ms). The times are from the command's start to the last change of the terminal area on screen, at 60 frames a second. In each of 5 starts, the 62 characters typed into the box of the tab in front while all ten projects loaded were in the box. That instance loads a project on its host in about 90 ms (the `project` step of the clicks before), where the owner's Mac took 449 and 571 ms, so there the loads will take some seconds; that was not measured. See the known gaps for what it leaves. | `test_a_project_with_a_waiting_tab_loads_behind` (an SSH project on a second mock host, its tab, the project in front and the keys), `test_waiting_projects_load_in_the_order_of_last_use`, `workspace::multi_workspace_tests::test_a_project_opened_behind_leaves_the_keys` (each failed before the change), `test_a_waiting_tab_of_another_window_loads_no_project_here`, `test_the_time_limit_of_a_load_behind_ends_before_the_project_joins` (each failed before its fix); `tabs_back_without_a_click` in `preload_scenarios.py` (e2e, see Tests) |
| A sidebar starts with no links while old tabs still exist | Clicking a background session opens a second tab; an interactive SSH session gives the "Runs in another terminal" notice, unless Claude titled its tab after it. | `test_clicks_after_zed_restarts` |

### SSH connection drops

| Event | What happens | Test |
|---|---|---|
| Terminal tabs | The shell and what it runs go on in `zed-term` (or the terminal's tmux server); the tab's `ssh` starts again with `attach_term.sh again <id>` and the tab's id from before, so the keeper gives the tab's old connection, which the host may hold for a while yet, up for it, and the tab gets the screen and scrollback as they are now, with what came while the connection was away; or it shows "This terminal ended while the connection was away." | `terminal_scenarios.py` (output while the connection is away) |
| pi tabs | pi keeps running under `zed-term` or in its tmux server; the tab starts its ssh again with `again <id> <attach name>` and the tab's `ZED_TERM_TAB` from before, which attaches, or shows "This session stopped while the connection was away" when Stop or pi's own exit ended it. When pi went down with the host, as in its daily reboot, the script starts it again in the tab with `--session` first (since 2026-11-08; before, the tab showed the note): no pi shows the session (its running file, whose pid must have the `procStart` it names), while what kept it is still there, the record of its `zed-term` or the socket of its tmux server, which pi's own exit and Stop remove. pi's running file alone can't tell, as the host's reader removes those of pis that are gone, also before the tab connects again. | `pi_scenarios.py` (0.3 s), `a_pi_that_went_down_with_its_host_starts_again` in `pi_driver.rs` |
| Rows of the host | Dimmed, no badge, no Stop button; unless another window of Zed is still connected to the host, the header says why, from this window's projects on the host (`host_link`, `host_detail`): "<host> (connecting…)" while Zed connects or tries again, with the last attempt's error and "Zed tries again every 30 seconds; a click on a session tries at once." in its tooltip; "<host> (server stopped)" once Zed's server there has exited ("A click on a session opens the project again."); "<host> (gave up)" after about a day of attempts, with the last error and "Use Reconnect in the project."; and "<host> (not connected)" when no project of this window is on the host (before 2026-10-23 it always said "(not connected)", and the reason was only in Zed's log). The statuses read last stay in the store but don't show. A missed heartbeat, after which Zed connects again only when more follow, counts as connected (`remote::is_up`), here and wherever the sidebar asks whether a project is connected (clicks, Stop, the close prompts, the host's reads, restoring tabs), so a short drop never shows this (before 2026-10-18 a missed heartbeat showed the host as not connected for a moment). Zed sends a heartbeat every 5 s also while nothing else comes from the server (`RemoteClient::heartbeat` in `crates/remote`; before 2026-10-18 it stopped after the first one that was answered until the server sent something else, so a server that stopped answering on an idle connection was never noticed). | `test_clicks_while_the_connection_is_down` (the badge and the kept status) |
| Tabs on the host | Every terminal on the host goes over Zed's shared SSH connection to it, which a reconnect keeps while it still reaches the host (on Unix clients; see the known gaps), so when only Zed's server stopped answering the tabs keep running. When the connection is gone, a sidebar tab on a Unix host keeps its terminal (since 2026-11-05; before, it ended and a new tab opened in its place): its `ssh` ends with 255 and the terminal waits (`Terminal::keep_on_exit`, `waits_to_respawn`): the task still counts as running, no line about its end is written, the screen stays as Claude left it, drawn at 60% (`TerminalView`), and the box's bottom row says "Reconnecting to <host>…". A message you send meanwhile waits ("Sends once the connection is back", also longer than the 10 s it waits for Claude's input row otherwise; Escape takes it back) and goes once the `ssh` that started again has written something (`Terminal::silent_since_respawn`, `respawn_silent`, since 2026-11-22) and the terminal showed Claude's input row from then on, and no sooner than 1.5 s after the start (`RESPAWN_SETTLE`), as the screen until Claude draws is the one from before; until that first output the box still says "Reconnecting to <host>…" and the message "Sends once the connection is back". Before 2026-11-22 only the 1.5 s counted, and the input row of the screen from before passed for Claude's: over a link with 700 ms of delay a message sent while the connection was away was pasted into the `ssh` that still connected, whose terminal in line mode showed it and handed it on line by line; Claude took it whole only as the terminal still put the old program's brackets around it, and got a message of two lines as two messages once those were off (`a_message_sent_while_a_slow_connection_comes_back_goes_once` in `box_send_scenarios.py`); keys typed into the terminal meanwhile go nowhere, as no program runs. A terminal that starts its `ssh` again first turns off what the program before had asked it to send: mouse and focus reports, brackets around pasted text, the wheel as arrow keys, the application's cursor keys and keypad (`INPUT_REPORTS_OFF` in `Terminal::respawn`, since 2026-11-22). The new `ssh` leaves its terminal in line mode, which echoes what it gets, until it is connected, and Claude's fullscreen renderer asks for a report of every move of the pointer: on 2026-11-22 a MacBook woke, the tab's `ssh` took 25 s to connect, and each move of the pointer over the tab wrote "^[[<35;54;28M" after Claude's prompt, rows of it. zed-term sets the modes of the screen it kept again when it attaches (`test_a_program_started_again_gets_no_reports_the_one_before_asked_for` in the terminal crate; `the_pointer_over_a_tab_that_connects_again_writes_nothing` in `~/e2e-sb/scenarios/box_send_scenarios.py`, over a link with 700 ms of delay, which showed the same rows with the build before). The tab's `ssh` starts again in the same terminal, with the same link, box and place (`respawn_waiting_tabs`, checked every 2 seconds and each time Zed's connection to the host changes, so at once when Zed is connected again), running the attach script with `open <session> again` whatever it ran first, through a command built again from the connection Zed has then (`Project::remote_task_shell`, as the one from before points at a ControlMaster that is gone), once Zed is connected to the host again (`Connected`, not a missed heartbeat) and someone used this Mac in the last minute (`user_is_present`: a Mac that wakes for maintenance with its lid closed connects again too, and the session would take this tab's size from another Mac in use). With `again` the script ends the tab with exit code 1 and "This session stopped while the connection was away. Open it again from the sidebar." when Stop ended the session meanwhile, as on another Mac (Claude Code lists a job as `stopped` only after `claude stop`), or Claude Code knows no job of it; a session that went down with the host, as in its daily reboot or a crash, starts again in the tab (before 2026-11-08 every session that didn't run stayed stopped, and the tabs of a host's reboot showed the note). While the tab waits, starts its `ssh` again and for 30 seconds after, it keeps its link whatever the host's list says (see "How a row finds its tab"). The host knows all that at once, so the tab doesn't wait for the host's list, which comes seconds later (in the e2e slots on 2026-11-05 the tab's `ssh` started again 4 s after Zed connected while it waited for the list, 1 s after without). A tab not linked to a session `JOB_TITLE_WAIT` after the drop ends as a dead tab with the line about its end (`finish_waiting`) (a new session's tab before Claude named its job), and one whose `ssh` ended with 255 within 10 s of starting three times in a row (`RESPAWN_QUICK_END`, `RESPAWN_TRIES`: 255 also comes from a host that refuses another session on the connection, or from a remote command ended by a signal); such a dead tab opens again by itself in a new tab no sooner than a minute later (`REATTACH_GAP`). Only an `ssh` that started counts, towards giving up and as `tab-ssh-again` in the usage record (since 2026-11-18): a tab's `ssh` often ends a moment before Zed notices that the connection is gone, so the sidebar tries to start it while the project still counts as connected, and the command can't be built ("no remote connection"). In the MacBook Pro's log of 2026-11-18 that was 89 of 370 tries, 13 of the 32 at 18:32:28; each was recorded as a start before anything ran, so the next look counted it as an `ssh` that ended right after it started, and three of them in a row would have ended the tab (the log has no tab that gave up); about a quarter of the usage record's `tab-ssh-again` until then stand for no `ssh`. Such a try now leaves the tab waiting as it was, with a line in the log at info level, and the tab starts once Zed is connected; a start that fails while Zed is connected counts like an `ssh` that ended at once, so it isn't tried every 2 seconds for good. In a host's tmux kept session (see "The attach scripts") `claude attach` goes on while the connection is away and Claude's screen comes back from tmux at once; without tmux the new `claude attach` draws it (0.12 s for a 2.7 MB transcript, measured on 2026-11-04). On a Windows host the tab ends with its connection as before, as a new terminal there takes the session over: its `ssh` ends with an error, the tab stays with a line saying the task ended and why (the box hides no rows of an ended tab, so the line is in view) (Zed clears the rest of each line it writes there, also on the row a long line wraps onto, so the end line doesn't run into the screen the program left), and becomes a dead tab; once Zed is connected again, a click on its session closes the dead tab and opens a new one, and a dead tab of a background session opens again by itself on the terms above (`reattach_dropped_tabs`, `reattach_due`) with a minute between two (`REATTACH_GAP`), through the tabs to reopen (`queue_reopen`, shared with a project that left the window): in front and with the keys when the dead tab was, in the dead tab's place, and the dead tab hands what you wrote in its box to the new tab's box as it closes (`replace_dead_tab`). When the project's server is gone and a click or Zed's Reconnect replaces the project, its session tabs come back in the new one, its dead tabs included (see the click table and "Closing a tab"). Background sessions keep running on the host; interactive ones end with their `ssh`. Shell tabs you opened in the SSH project close together with their `ssh` once you typed in them; one you never typed in stays open and dead, without a message. Both are Zed's own behavior. | `test_a_dropped_tab_of_a_running_background_session_starts_again_in_place` (also giving up after three quick ends), `test_a_waiting_tab_starts_again_as_soon_as_zed_reconnects`, `test_a_dropped_tab_waits_while_nobody_uses_the_mac`, `test_a_try_that_starts_no_ssh_doesnt_count_towards_giving_up`, `test_a_dropped_tab_in_front_stays_in_front`, `test_a_dead_tab_of_a_failed_script_or_an_ended_session_stays` (a session stopped while the connection was away), `tests::attach_script::a_session_stopped_while_the_connection_was_away_stays_stopped` (also: one that went down with the host starts again), `test_a_waiting_tab_keeps_its_session_while_the_host_lists_it_as_stopped`, `test_a_tab_titled_after_the_transcript_and_a_dropped_connection` (only the tab's own `ssh` ends there; a click keeps the waiting tab), `a_message_waits_while_the_connection_is_away`, `test_a_task_that_ends_with_the_kept_code_starts_again_in_place` in `crates/terminal`, `test_reattach_due`, `appended_text_goes_below_the_rows_a_program_left` in `crates/terminal/src/alacritty.rs` (the end line) |
| The host reboots | Every process there ends: the sessions, `zed-term`, whose records in `~/.cache/zed-term/kept` stay as nothing removes them at shutdown, and Zed's server. Once the host is back Zed finds its server gone ("server not running", 90 s after the 09:03 reboot on 2026-11-08): the project in front opens anew by itself (`recent_projects::disconnected_overlay`), and so do the window's other projects on the host that have session tabs, behind it and one at a time, once a connection to the host runs again, as the one the project in front made (since 2026-11-19, see the end of this row); a project without a session tab, and one whose opening failed, open anew on a click on one of their sessions. The session tabs come back in the new project (see the click table), where the attach script (`open <id> back`, as this run of Zed showed those tabs) starts again a Claude session that Stop didn't end. When Zed itself starts again before such a tab came back, its saved tab is one from last time, which starts nothing: the session comes back in its tab only while it still runs, as the boot script started it (it then runs for an hour without a terminal before Claude Code lets it go). Until then the waiting tabs keep their links (see "How a row finds its tab"; on 2026-11-08 a click meanwhile dropped five, and those tabs closed). A tab whose connection dropped while Zed's server still runs starts its `ssh` again with `again`, which now also starts again a Claude or pi session that went down (the rows above). A Claude session the sidebar stopped meanwhile, on any Mac, stays stopped, for `again` and for `back`: the attach script finds the file Stop left for the job (`~/.cache/zed-claude/stopped/<job>`, see the Stop table), or Claude Code's state "stopped"; a click on the session's row removes the file and starts it. Until 2026-11-17 only the state counted, and Claude Code calls a job "stopped" only when `claude stop` ended a turn: one whose turn was done stays "done" with no process, as one it let go by itself (checked with 2.1.322 and 2.1.325 in a config of their own). On 2026-11-16 the user stopped a session on the Mac mini at 20:45 and 21:27 and another at 21:06, and the MacBook's tabs of them, whose connection had dropped, started them again at 20:48 and, as that Mac woke, at 22:54. On the devbox the boot script `~/.local/bin/claude-resume-after-reboot` (outside this repository, run from an `@reboot` cron entry) starts them before Zed comes back: a minute after boot it runs `claude respawn` for each job whose `kept/claude-<job>` record is from before the boot and whose state isn't `stopped`, and for a job a turn of which the reboot cut off it also types a message about the reboot into it (before 2026-11-08 it started only the latter). The projects behind the one in front (since 2026-11-19): until then each waited for a click on one of its sessions, and the click waited for the project to open again, so after the devbox's reboot of 09:03 the first click in every project of the window waited, each day. That is the wait the owner asked about that morning; the load behind after a start had left it, and made it one for every project it loads. The sidebar's look every 2 seconds (`load_waiting_projects`, `next_waiting_project`) now also takes a project of the window whose connection is gone for good (`gone_project`: Zed's `Disconnected`, as after "server not running") and that has session tabs, in one line with the projects that wait after a start, one at a time, the one whose session was used last first. It does so once a connection to the host runs (`remote::has_active_connection`: the project in front opened anew, a click opened one, or another window is connected) and someone used this Mac in the last minute (`user_is_present`, as for the project in front: a Mac that wakes with nobody there starts no servers). It goes the way of a click on a session of such a project (`open_remote_folder_with`, with `behind`): the project's tabs wait in the tabs to reopen and come back in the new project with `open <id> back`, which attaches to a session that runs, starts again one the reboot ended (on the devbox the boot script has started those by then), leaves one that Stop ended and takes no session from another Mac; a click on a session of the folder meanwhile is kept and waits (`replacing_folders`, `claim_folder_open`). Where the click calls `recent_projects::open_remote_project`, which brings the project forward and shows Zed's connection dialog, this calls `recent_projects::reopen_remote_project_behind`: the new project connects over the connection that runs (`connect_reusing_pool`, which shows no dialog and asks nothing), joins the window behind the project in front (`OpenMode::Add`; the keys stay where they are, as for a load after a start) and gets the stale project's saved workspace (`MultiWorkspace::reopen_with_saved_workspace`), which its waiting tabs name; then the stale project leaves the window, unless unsaved changes of it wouldn't come back. Zed's own Reconnect and a click's open return at once meanwhile (`is_being_reopened`). The tab that had the keys when you left the project takes none as it comes back (its entry in `tabs_with_keys` goes), as you type in the project in front. Each stale project is tried once (`replaced_behind`): one that didn't open stays as it is for the click, with a line in Zed's log ("couldn't load … behind the project in front"), and the usage record has `project-loaded-behind` with `anew`. The 60 s limit counts while the new project isn't in the window, as for a load after a start. Not the project in front, which Zed opens anew by its own rule; and a host without a connection, as when the project in front is on this machine, stays for the click as before (known gap 63). | `test_a_project_behind_whose_server_is_gone_opens_anew_behind` (a project loaded behind on a second mock host loses its server and the host's connection: nothing happens; once a connection runs again the project opens anew behind with the stale one's saved workspace, the stale one is gone, the tab is back with `back`, the project in front and the keys are where they were; it failed before the change), `projects_open_anew_after_the_servers_end` in `reboot_scenarios.py` (e2e, see Tests), `killed_while_away` in `~/e2e-sb/scenarios/reconnect_scenarios.py` (every process of the host killed while the network is away), `test_a_waiting_tab_keeps_its_session_while_the_host_lists_it_as_stopped`, `a_tab_that_comes_back_in_this_run_leaves_a_stopped_session_stopped`, `a_tab_from_last_time_starts_no_session`, `a_session_stopped_while_the_connection_was_away_stays_stopped`, `a_session_the_sidebar_stopped_stays_stopped_until_a_click`, `sidebar_stop_stays_stopped` in `reconnect_scenarios.py`, `a_pi_that_went_down_with_its_host_starts_again`; the boot script: tried with a fake home (`DRY_RUN`, `REBOOTED_AT`) |
| Clicks | See the reconnecting and "server is gone" rows of the click table. A click on a session of a host Zed reconnects to has it try again at once. When this Mac wakes from sleep, Zed's connections that wait between attempts try again at once too (`RemoteClient` subscribes to `on_system_wake`), as GPUI's timers stand still while the Mac sleeps and a wait from before the sleep would go on after it. | `test_clicks_while_the_connection_is_down`, `test_a_click_on_a_reconnecting_host_tries_again_at_once`, `test_retry_now_ends_the_wait_between_attempts` in `crates/remote` (the wake itself: no test, GPUI's test platform has no wake) |
| ACP adapter exited with the connection | A list whose request fails because the adapter exited starts it again once and sends the request again. | `test_is_closed_connection` (recognizing the error only) |

### Status changes, pop-ups and sounds

`track_status` runs in each window's sidebar when the store changes. The
shared state (`SharedState`, one per Zed app) makes sure each change pops up
once.

* A session that starts needing permission or an answer gets an alert.
* A session that goes from working to idle has ended a turn
  (`SharedState::turn_ends`), which `settle_turn_ends` tells once its job
  file says how (`turn_end`): with a ScheduleWakeup still to come, it waits
  to go on by itself, which gets no mark and no alert and drops a mark from
  before (also a "finished" mark that came before an SSH host's transcript
  end told of the wakeup, `drop_marks_of_wakeups`); a job file whose turn
  still runs (`tempo` "active") is from before the turn's end and is waited
  for, as the store changes and every 2 seconds, up to 10 seconds
  (`JOB_FILE_WAIT`), after which the turn counts as finished; "blocked" with
  something in `needs` other than the placeholder is waiting for your
  reply; "failed" stopped with an error; anything else, and a session with
  no job file, finished. Each of the last three gets its mark and an alert:
  "Waiting for your reply" (amber speech bubble, `needs` as the card's
  second line in amber), "Stopped with an error" (red cross, "Stopped with
  an error: " and `detail` in red), or "Finished while you were away"
  (pink dot). Once you saw it, the card goes gray, and for the first two its
  second line keeps the question or the error in gray (`second_line`,
  `turn_end_now`). The tooltip shows `needs` or `detail` in full. An idle
  card whose command still runs in the background says "In the
  background: " and the first line of `detail`, the progress line Claude
  keeps in the job file (as "pushed the fix; CI rerunning on Windows"),
  or "Running a command in the background" without one (since
  2026-11-06; before, always the latter). A turn
  that starts drops the mark of the turn before, as after a reply from
  another Mac. Statuses seen for the first time, as when Zed starts or a
  host is first read, don't alert
  (`test_a_turn_that_asks_marks_its_session_waiting_for_your_reply`,
  `test_turn_end_outcomes`, `test_second_lines_of_turn_ends`).
* No alert for hidden sessions and projects, or when you are looking at the
  session: the terminal tab you are typing in, in the terminal panel or
  dragged into the center, runs it (local interactive sessions by pid,
  background and SSH sessions by their linked tab in any window's sidebar,
  an SSH session you typed `claude` for by the tab Claude titled after it).
  Looking doesn't count while you are away, when nobody looked at the Zed
  window in front for 3 minutes (`is_watching`, `user_is_away`,
  `AWAY_AFTER`; watching Claude work for a minute or two without a key or
  a click still counts as being here): a session that finishes or asks
  while you are away alerts also in the tab you left it in, and its unseen
  mark stays until you look again (before 2026-10-23 you came back to no
  sound, no pop-up and no mark). You look at the window in front when it
  got a key press, a click or a scroll in those 3 minutes
  (`Window::last_input_at`; what an input method composes or commits
  counts as a key, `Window::record_input`, `PlatformInputHandler`: macOS
  gives a key to the input method first, and GPUI sees no key the input
  method took, so while you wrote a message in Chinese for more than 3
  minutes the session in front alerted and kept its mark as if you were
  away; found by reading the code on 2026-11-19,
  `text_from_an_input_method_counts_as_input_to_the_window` in `gpui`),
  or came forward in them while someone used
  this machine (`note_window_came_forward`, `SharedState::window_came_forward`,
  also for the window in front as Zed starts): the two things a tab in
  front takes its session back for (see "Several windows and Macs"). The
  second one is for a window you switch to with Cmd-Tab and read without
  a key. Until 2026-11-19 "away" was the machine's idle time
  (`seconds_since_input`), which is right for "someone is at this Mac"
  and wrong for "someone looks at this window": two Macs with one
  keyboard and trackpad both count every key, and each Mac's Zed window
  stays its active one. The Mac you were not at, with a session's tab in
  front, took a turn that ended there as seen, made no sound and put the
  turn on the host, and the Mac you were at dropped its mark and, since
  the wait of 2026-11-18, made no sound either: of the 111 alerts of
  2026-11-13 to 2026-11-18 that count as seen on the other Mac, 11 came
  5 to 55 s after an action on another session on the Mac that rang (on
  2026-11-13 at 20:32:29 session 0a4d5de1 on the MacBook Pro, 10 s after
  a message sent there and 332 s after the last action on the Mac mini).
  The sidebar itself also took the mark of the session in front away
  with every frame it drew, asking only where the keys were
  (`is_looking_at`, from before 2026-10-23), so with the sidebar open
  "away" never held; it asks the same as the rest now. The other uses of
  the machine's idle time mean "someone is at this Mac" and stay: tabs
  whose connection dropped start again (`someone_is_here`), a host's
  earlier sessions are listed (`history_list_wait`), a window that turns
  active takes its tabs' sessions back and counts as looked at. The
  box's claims of a session's size (`may_claim_size`, `used_since`) also
  go by it, see the known gaps
  (`test_a_turn_that_ends_in_a_window_nobody_used_alerts`).
* No alert either for a turn you saw on another Mac (since 2026-11-18,
  `ClaudeSidebar::alert`). The Mac you look at a session on puts the turn
  on the host (see "Marks on hosts"), and that reaches the other Macs a
  moment after the status itself: the write is a command on the host, and
  the other Mac reads the file as the host's server tells that it changed.
  So for a session on an SSH host whose marks this Mac reads
  (`SharedState::host_marks` has the host, which leaves out Windows hosts
  and this machine), the sound and the pop-up wait 2 seconds
  (`SEEN_ELSEWHERE_WAIT`) and come only when the turn is still untold: for
  a turn that ended, its unseen mark is still there, which goes as a Mac
  sees the turn, here or elsewhere, and as the session goes on; for a
  session that asks, it still asks; and for both, the host has no word
  that a Mac saw that turn (`SharedState::saw_turn`), and you don't look
  at it here. The unseen mark shows at once, as before, and goes as the
  host's word comes; a turn the host already has as seen when its end
  gets here gets no mark and no alert (`settle_turn_ends`). Until
  2026-11-19 the alert of a turn that ended asked for its mark alone,
  which missed two orders: the host's word before the turn's end (the
  mark came after it and stayed until the host's marks next changed, with
  its sound and pop-up; 1 of 330 ends reached the two Macs more than
  0.5 s apart), and a switch to the session's tab during the wait, by the
  tab bar or a key, where the mark goes only with the next look every 2
  seconds, so the alert could come while you looked at the session.
  A turn nobody saw alerts on every Mac, 2 seconds later than before.
  Before, every Mac alerted at once, and only the mark and the pop-up were
  taken back when the host's word came: from 2026-11-13 to 2026-11-18 the
  Mac mini rang 94 times, 70 of them with a pop-up, for a turn the user
  watched end on the MacBook Pro beside it (4 sounds and 4 pop-ups in 53
  seconds on 2026-11-18 from 19:50:35, while the user wrote to one session
  on the MacBook Pro), and the MacBook Pro 17 times for one watched on the
  Mac mini. The two Macs learned of the same status change within 0.3
  seconds of each other 19 times in 20 (687 changes both recorded); how
  long the host's word then takes was not measured on the Macs, so each
  mark that goes this way is written to the usage record (`seen-elsewhere`,
  see "The usage record"), where one that comes later than 2 seconds after
  its `status` event shows as an `alert` just before it
  (`test_a_turn_seen_on_another_mac_makes_no_alert`). What this leaves is
  in the known gaps.
* No sound and no pop-up on a Mac while you are at another one (since
  2026-11-19, `ClaudeSidebar::used_on_another_mac`). A Mac whose Zed
  windows get keys, clicks or scrolls tells the host when the last one was
  (see "Marks on hosts", in use). For a session on an SSH host whose marks
  this Mac reads, an alert that is due after its 2 seconds is left to
  another Mac when that Mac's Zed was used in the last 3 minutes
  (`AWAY_AFTER`) and later than this Mac's own: this Mac keeps the unseen
  mark of a turn that ended, the row of a session that asks shows that it
  asks, and the usage record gets `alert-left-to-other-mac`. So of the Macs
  whose Zed was used in the last 3 minutes the one used last alerts, by
  the rules above, and alone; a Mac that nobody used takes nothing from
  the others, and with no Mac in use each alerts as before. The other Mac
  has the alert only while it counts as in use: this Mac asks again when
  3 minutes passed since that Mac's last use, as the host has it then,
  and gives the alert itself, by the same rules, when no Mac saw the turn
  and the session didn't go on (`alert-taken-back` in the usage record);
  while the other Mac goes on being used, it asks again 3 minutes after
  each later use. A Mac that left an alert knows only when the other one
  was last used, not whether it can still alert: until this came, later
  on 2026-11-19, a turn that ended after the MacBook Pro went to sleep,
  quit Zed or lost the host, within 3 minutes of its last key, had no
  sound and no pop-up on any Mac, where both alerted before
  (`test_an_alert_left_to_a_mac_no_longer_used_comes_here`). Until then a
  Mac knew only of itself, and took every turn that ended on a host while
  you were at the Mac beside it as one nobody would see: from 2026-11-13
  to 2026-11-18 the Mac mini rang 115 times, within 4 seconds of the
  MacBook Pro, for a turn that ended while only the MacBook Pro had been
  used in the 3 minutes before (the MacBook Pro 9 times the other way),
  and 22 times while both had been. The rule asks which Mac was used last
  and not only whether this one is unused, as you are at one Mac at a
  time, also in the 3 minutes after you moved over: those 22 are the Mac
  you had just left. What a Mac knows of another is never later than that
  Mac's real last use, so a Mac can only take another for used earlier
  than it was, and then both alert; two Macs can't both leave an alert to
  the other. "Used" is what the Zed windows themselves got
  (`Window::last_input_time`, `last_used_at`), as for "away" above: the
  machine's idle time counts the keys of one keyboard on both Macs. The
  time of a use is the time of day the window got the key, which the
  window keeps, and a Mac compares its own use with another's by it.
  As first written on 2026-11-19 it was worked out from the executor's
  clock, which on a Mac stands still while it sleeps, so the time since a
  key pressed before a sleep came out short by the sleep: a MacBook Pro
  that slept from 23:00:10, 10 seconds after a key it had not told the
  host of yet, to 09:00 would have told the host of a key at 08:59:50,
  and the Mac mini would have left its alerts to it for 3 minutes; awake
  again, it would also have taken its key of the evening for later than
  what the Mac mini told since, and alerted beside it (found by reading
  the code, fixed the same day, `test_a_key_before_a_sleep_keeps_its_time`,
  where the test's time of day goes on by ten hours alone). On a
  test instance with two Zeds on one host, the second not touched for 3
  minutes, a turn that ended while the first one's window was used gave a
  sound on both and a pop-up on the second before, and a sound on the
  first alone after (`test_the_mac_used_last_alerts_alone`,
  `two_zeds_alerts.py`, see Tests). What this leaves is in the known gaps.
* An alert also asks the window for attention.
* Sound, per `agent.play_sound_when_agent_done`: on macOS `afplay` plays Glass
  for finished and Submarine for "needs you", which includes waiting for
  your reply and stopped with an error; elsewhere Zed's own sound.
* Pop-up windows, per `agent.notify_when_agent_waiting`, unless Zed is in
  front with the sidebar open and you are not away (see above); the same
  condition counts as "visible" for a sound set to `when_hidden`. They close after 30 seconds, when the status
  changes, when you open the session from the sidebar, when you dismiss them,
  or, for a pop-up of a turn that ended, when you look at the session. Clicking one
  opens the session.
* The pop-up is two thirds as wide as the Agent Panel's (300 px) and shows
  the session's title, its folder with the host for an SSH session
  ("alpha (devbox)"), and the caption. The text gives way to the close
  button.
* The unseen mark goes when you open or look at the session, also on
  another Mac (see "Marks on hosts"), when you hide it, or when it stops
  running. Looking is checked whenever the store
  changes and every 2 seconds (`clear_watched_unseen`), as coming back to
  the Mac with the session's tab in front changes nothing in the store.
* The dot on the sidebar button shows while an unseen or "needs you" session
  that is not hidden and whose host is connected exists.

The end to end run of 2026-10-15 checked this section on Linux before the
turn outcomes of 2026-10-23, which unit and click tests cover.

### Several windows and Macs

* **A session shows where you look at it and use it** (since 2026-11-18).
  A session has one size, its owner tab's (see "Terminals", Tabs). A tab
  takes its session from another Mac or window when you open it (a click
  on its row, Enter, a send from the box), and by itself only while it is
  in front: as its window turns active, and once that window itself gets
  a key press, a click or a scroll. A tab in the back never takes a
  session; it takes it when you bring it in front. From 2026-11-15 to
  2026-11-18 every tab of the window you used took its session back in
  the background as soon as the machine had any input, so that a later
  switch to it changed the screen once. With one keyboard and trackpad
  for two Macs both Macs count every key, and each Mac's Zed window stays
  its active one, so the two Zeds took every session open in both from
  each other every 2 to 4 s for as long as you typed anywhere (found
  2026-11-18 on the Mac mini and the MacBook Pro, 5 sessions at a time,
  the tab in front showing the watching note half the time). What it
  leaves is in the known gaps.
* Hidden and pinned lists, unseen marks, statuses, pop-ups and the tabs to
  reopen are shared by all windows of one Zed. Links are per window, but a
  session that another window's sidebar links or is opening is never taken
  for a new session started in this window.
* **Marks on hosts** (since 2026-11-07, `marks.rs`). The marks of an SSH
  host's sessions and folders are kept on the host, one line each in
  `~/.cache/zed-claude/marks/marks.tsv`, so that every Mac shows the same:
  hidden and pinned sessions, hidden and pinned projects, each fork with
  the session it was forked from, the file you last looked at in a session,
  the turn of each session you last saw, and when each Mac's Zed was last
  used. Before, each Mac kept them in
  its own `claude_sidebar.json`, and a session you hid on the MacBook
  showed on the Mac mini (found 2026-11-07).
  * A click changes the list at once and the host's file through a script
    there (`MARKS_SH`), which holds a lock (`lock`, a folder; one left by a
    Zed that was killed goes after a minute) while it reads the file and
    writes it with only that mark changed, so two Macs that click at once
    keep both changes (`two_macs_changing_marks_at_once_keep_both`). A
    file is a tab-separated line per mark, which a shell script changes
    without tools to edit JSON, which a host may lack.
  * The host's reader reads the file with the rest of the host, at once
    when Zed's server tells it changed (the folder is watched as a hidden
    folder of the project, like Claude's files) and every 30 seconds
    (`MARKS_INTERVAL`), and every window shows it
    (`SharedState::host_marks`, the union with this Mac's own marks in
    `SharedState::marks`, which the list reads).
  * The marks a Mac kept for a host's sessions and folders in its own
    file, from before 2026-11-07 or while no window was connected to the
    host, go to the host the next time it is read, added where the host has
    none of its kind for that session or folder, and leave the Mac's file
    (`read_marks`). The Macs' marks add up: a session hidden on one Mac is
    hidden on all.
  * Seen turns: a turn of a session is told by when its status last
    changed in the host's records (`turn_of`, the registry's
    `statusUpdatedAt`), the same on every Mac. When you look at a session
    on a host on one Mac (its tab in front, and that Zed window used in
    the last 3 minutes, as for the unseen mark), and as a turn ends while
    you look,
    that Mac puts the turn on the host (`mark_seen`); another Mac drops its
    unseen mark of that turn or an earlier one and closes its pop-ups
    (`SharedState::set_host_marks`), makes no sound and no pop-up for it
    (since 2026-11-18 its alert waits 2 seconds for this, see "Status
    changes, pop-ups and sounds"), and marks no turn of a session that
    ended while Zed was closed that you saw on another Mac.
  * In use (since 2026-11-19, `tell_hosts_of_use`): each Mac's Zed has a
    name of its own, made once and kept in `claude_sidebar.json`
    (`mac_id`), and puts under it, on each host whose marks it reads, when
    one of its windows last got a key press, a click or a scroll (a `used`
    line, in milliseconds since 1970 by the Mac's own clock, as the window
    kept it when the key came: `Window::last_input_time`). It does so
    when that is later than what the host has from it, and at most once a
    minute for each host (`USE_TOLD_EVERY`); each window's sidebar checks
    every 2 seconds. A Mac nobody uses writes nothing. The other Macs read
    the line with the host's other marks and leave their sounds and
    pop-ups for that host's sessions to the Mac used last (see "Status
    changes, pop-ups and sounds"). The Macs compare these times by their
    own clocks, as no Mac knows the host's. What it costs: one command
    a minute on each host for each Mac in use (the marks script with `set
    used`, through Zed's connection: an `ssh` on the Mac, and on the host
    a login shell and the script's `mkdir`, `touch`, `awk`, `mv` and
    `rmdir`), and none while no Mac is used. Each write has every Mac
    connected read the marks, which then waits 30 seconds for its next
    read, and the other Macs' sidebars put their lists together again.
    Counted on a test instance with two Zeds on one host, from the execs
    of the marks script (`bpftrace`): 3 minutes of keys and clicks in one
    Zed gave 3 writes and 14 reads of the marks, the build before 12
    reads and no write; the 3 minutes after, with no Zed used, gave 1
    write (the last key) and 12 reads, as before.
  * The sessions and folders of this machine, and of a Windows host, keep
    their marks in the Mac's own file. Project order, sort by recent use
    and the tabs to reopen are each Mac's own, as
    they are about its windows.
* Two windows on the same SSH folder (a click in the second window opens it
  there too, or `cli -n`) each have a saved workspace of their own
  (`own_remote_workspace`): a project gets the saved workspace it is given
  (`OpenOptions::workspace_id`: at restart the one its window showed last
  time, after Zed's Reconnect or the sidebar's replacement of a project
  whose server is gone the one of the project it replaces), or, for a
  project that opens over a connection Zed already has, as a project group
  you switch to, the one its window holds for it
  (`MultiWorkspace::take_saved_workspace_for`: first the one of a project
  it takes the place of, `reopen_with_saved_workspace`, taken only by a
  project of the same paths (a project of other paths that opens first
  leaves it waiting; before 2026-10-18 it dropped it), which no caller
  outside the tests sets since 2026-10-18, then the one its project group
  had in that window last time, the host compared by its display name),
  else one
  of the folder's saved workspaces, tried in this order: those with a
  session, the one saved last first, then those of closed windows (saved
  without a session) (`remote_workspace_ids_for_roots`, ordered by
  `session_id IS NULL` and the time of the save), else a new one, with
  nothing read from another window's. The position and size of a new
  window come from the saved workspace it asked for, or the folder's first
  row no other window shows or holds, no project is opening with
  (`OpeningWorkspaces`), and, while the last session's windows come back,
  with no session, as `own_remote_workspace` offers then
  (`restoring_session`), else the default
  (`remote_workspace_position_from_db`,
  `test_a_new_ssh_window_doesnt_take_another_windows_position`; before
  2026-10-18 they came from the folder's newest row, another window's, so
  the new window covered it, and until later on 2026-10-18 from a row of a
  window still coming back, which then came back on top of the new one).
  The new window opens with the row whose place it took, and holds it in
  `OpeningWorkspaces` while it connects and while it tries again after a
  failure (`claim_remote_workspace_place`, `SavedWorkspacePlace`), so a
  second new window of the folder meanwhile takes another place, and no
  other window's save deletes that row meanwhile
  (`test_a_new_ssh_window_takes_no_place_another_window_will_have`,
  `test_a_new_window_keeps_the_place_it_took_while_it_connects`; before,
  both windows opened at the same place). It lends the row to its own
  project, which opens with it without a moment in which another window's
  save could delete it (`lend_to`; before 2026-10-19 the hold went right
  before the project claimed the row after a database write, and on Retry
  nothing held it; `test_a_new_windows_project_takes_over_the_place_it_holds`).
  Only one project of the window takes the row over at a time
  (`OpeningWorkspaces::take_over`): another open in the window meanwhile,
  as one from the sidebar over the same connection, opens with another
  workspace; once the first one's open failed, the next try takes it over
  again (before 2026-10-19 both could open with it and save over each
  other). A project of the window keeps the saved workspace it shows,
  with or without a lent place: another open of the folder in the window,
  as "Open in Claude Sidebar" right after a click's open of it, takes
  another saved workspace or a new one, while an SSH project without a
  connection now, also one connecting again, gives its own to the project
  that takes its place (`own_remote_workspace`, `shown_in_window`;
  `test_a_second_open_in_a_window_takes_no_workspace_its_project_shows`;
  before 2026-10-19 only a lent place was guarded, and two projects could
  save over each other). Once an open has chosen a project to replace,
  that project hands its saved workspace over also when its connection
  comes back while the new one connects (`hand_over_saved_workspace`;
  before 2026-10-19 the new project then took another row and the old one
  went with its layout and editor tabs). If that open gives up, the
  project keeps its saved workspace again. The same holds for a local folder: a second open
  of it in a window whose project shows its saved workspace takes another,
  and an open that claimed a row its window's project shows by then takes
  a new id (before 2026-10-19 two local opens of a folder in a window could
  share one saved workspace;
  `test_a_second_local_open_in_a_window_takes_no_workspace_its_project_shows`).
  On 2026-10-19 for a while a project connecting again kept its row from
  the project replacing it, which then opened without its layout and
  unsaved buffers.
  When another new window of the folder claimed the row between the read
  and the claim, as two windows opened at the same time, it reads again
  without that row (at most three times; before 2026-10-19 the second
  window took the first one's bounds;
  `test_two_new_windows_at_once_take_different_places`); when every read
  found a row another window claimed first, the window opens at the
  default place, with no saved workspace (before 2026-10-19 it took the
  last row's bounds and covered that window). It skips a saved workspace another
  window shows or holds for one of its project groups it hasn't opened
  since the restart, or for the project that takes the place of one whose
  server is gone (`waiting_group_workspaces`, which counts only groups
  still in that window and the window's `reopen_with`; the window the
  project opens in doesn't count) and one another project, SSH or local,
  is still opening with (`OpeningWorkspaces`, a global of the app, held by
  the `OpeningWorkspace` guard until that project is in its window or
  failed to open; before 2026-10-18 two projects opening one folder at the
  same moment took the same saved workspace, and the second ended the
  first's server on the host). A save of another window's project keeps
  the saved workspaces projects are opening with (`save_workspace_keeping`),
  as one of a window closed long ago has no session yet and was taken for
  an old one of the folder: before 2026-10-18 such a save deleted it while
  the server started, and the opening window lost its editor tabs and
  their unsaved contents
  (`test_a_workspace_a_window_opens_with_stays_when_another_saves`). An
  open claims a saved workspace before it reads it
  (`claim_saved_workspace`), and the write of a save that deletes old
  rows of the folder holds the claims until it committed, a write of its
  own after the rest of the save, so a claim waits for no more than those
  deletes, and a save that deleted an old row of the folder first leaves
  the open to choose another, and one that comes later keeps it; the
  project then saves once before it lets go of the claim
  (`save_while_claimed`), so the row has this session and window before
  another window's save looks at it (before 2026-10-18 a save could delete
  the row between the open's read and its claim, or before the opened
  window's first save, and the window lost its editors)
  (`test_a_workspace_another_save_deleted_after_it_was_chosen_isnt_opened_with`).
  Once it has chosen, it looks at the windows
  again, and takes a new id when another window shows the chosen one by
  then. While the last session's windows come back (`session_restored()`
  false while any restore runs: `mark_session_restoring` counts the
  restores running and `mark_session_restore_ended` marks the session
  restored once none runs, also when they come back again in the same run
  of Zed, as after a click on the Dock icon with no window open, and when
  that second restore begins while the first still waits for a connection;
  before 2026-10-19 the rules were off then, and for a while the end of the
  first of two restores turned them off while the second ran), a project not given a saved workspace, SSH or local, skips
  every row with a session, also one of a session before that a window
  keeps for a project group it didn't open since; only closed windows' rows
  (no session) are offered then, and after the restore every row no window
  shows or keeps (`remote_workspace_ids_for_roots` and
  `local_workspace_ids_for_roots` while restoring; before 2026-10-18 a
  local folder opened then could take the row of a local window held back
  by an SSH window before it, and before 2026-10-19 rows of sessions before
  were offered during the restore, and a window coming back later lost its
  group's layout), so a folder opened in a window that is back doesn't take the
  row of a window that isn't back yet (before 2026-10-18 it could, and that
  window came back with a new id and its tabs opened elsewhere; found by
  reading the code). A project that opens with a connection of its own, as at restart,
  after Zed's Reconnect, the sidebar's replacement of a project whose
  server is gone, or from the remote projects dialog, names its server on
  the host after its own workspace id, so it doesn't take another window's
  server; a project the sidebar opens with a click on a card connects
  through `remote_connection::connect_with_modal`, whose server
  is named by `ConnectionIdentifier::setup()` (`setup-<n>-<tag>` with a
  number counted up within this Zed, and the release channel in front
  outside Stable, as `dev-setup-<n>-<tag>`; a workspace's is
  `workspace-<id>-<tag>`). Each
  window saves the saved workspace of each of its project groups
  (`SerializedProjectGroup::workspace_id`: that of the group's open
  project, for a local group one whose folders are the group's, not a
  linked worktree's, else the one remembered from last time), and Zed puts them back
  into the window when it restores it (`remember_group_workspaces`), so a
  project group you switch to after a restart gets its own window's saved
  workspace, and with it its Claude tabs, and a window that never had the
  folder doesn't take another window's
  (`test_ssh_project_groups_keep_their_saved_workspaces` in
  `crates/workspace`). Zed's
  database had a unique index of one saved workspace per folder and host
  (`ix_workspaces_location`), which made every save of the second window
  fail; `save_workspace` drops it the first time it saves a workspace (it
  looks for it in `sqlite_master`; there is no migration for it). Saving a
  workspace deletes other rows of the same folder only when they have no
  session (a closed window's) or are an older row of the same session and
  window (`save_workspace_keeping`); a row any window shows or keeps for a
  project group it hasn't opened this session (`waiting_group_workspaces`)
  stays too. So does the row of every project in Zed's windows
  (`LiveWorkspaces`, which each project fills at its saves and which
  forgets it when the project goes), as a save runs while its own window
  is updated, where that window can't be read (before 2026-10-19 a second
  project of the folder in the same window, as after two opens of it at
  once, lost its row;
  `test_a_save_keeps_the_saved_workspace_of_another_project_in_its_window`).
  The deletion looks at those projects as it deletes, not as the save
  began: a project of the folder that opened, saved and let go of its
  claim while another save of the folder ran keeps its row (before
  2026-10-19 that save could delete it;
  `test_a_save_keeps_the_row_of_a_project_that_opened_meanwhile`).
  The deletion runs only after the save itself went through: a
  save that failed, as on a full disk, leaves the folder's old rows (before
  2026-10-19 the deletion ran anyway,
  `test_a_failed_save_leaves_the_old_rows_of_its_folder`). Rows of other windows stay whatever their session, as after a
  restart the windows come back one by one and the first one saves before
  a later one is back to say which rows it keeps
  (`test_a_workspace_of_a_session_before_the_last_one_stays`; on
  2026-10-19 for a while rows of a session before the last one went, and a
  window back later lost the layout and editors of a project group it
  hadn't opened for two restarts); the rows of other windows of this Zed
  session or the last one stay, whose windows come back
  one after another and may not be back yet, also when a closing window
  saves itself without a session (before, the first window back after a
  restart deleted the second one's row before it came back). At restart each window comes back with its own saved
  workspace, so its size, place, editor tabs and session tabs are its own.
  Zed's Reconnect, also the one Zed starts by itself once the server
  exited and you use the window, looks for a project of the folder in the
  window that asks first (`find_existing_workspace` puts the requesting
  window first; its own project, whose connection is gone, means a new
  connection), so the second window of an SSH folder can reconnect (before
  2026-10-18 Reconnect found the first window's working project of the same
  folder, only brought that window forward and stopped;
  `test_existing_workspace_of_the_requesting_window_comes_first` in
  `crates/workspace`). When the window that asks has the folder's project
  with a dead connection, as with Open from the remote projects list after
  the server ended, `open_remote_project` gives the new project the dead
  one's saved workspace and removes the dead one once the new one opened
  (`remove_replaced_workspace` in `remote_connections.rs`, unless its
  unsaved changes wouldn't come back); before 2026-10-18 the dead project
  stayed next to it with the Claude tabs, and a click on a session card
  went back to it. The Reconnect's own removal of the old project skips
  one that is already removed. Zed's Reconnect passes the saved workspace
  of the old project
  (`database_id()`), opens the new project and then removes the old one;
  `MultiWorkspace::detach_workspace`, which clears a saved workspace's
  binding to the window's session when its project leaves the window,
  keeps it while another project of the window has the same saved
  workspace, as the new one has then, and the removal's close keeps the
  row in the window's session then too (`prepare_to_close` with
  `ReplaceWindow` skips `remove_from_session` when `keeps_saved_workspace`;
  before 2026-10-18 the removal first saved the row without a session, and
  another window's save of the folder could delete it before the new
  project opened; `test_a_replaced_project_keeps_its_saved_workspace_in_the_session`
  and `test_a_project_replaced_by_one_with_its_saved_workspace_keeps_it_in_the_session`
  in `crates/zed`, and `test_local_workspaces_of_windows_not_back_yet_stay_theirs`
  in `persistence.rs`; before that, the binding was cleared, the row counted as
  a closed window's, and another window's save could delete it). The
  sidebar's replacement of a project whose server is gone
  (`open_remote_folder_with`) opens it as Zed's Reconnect does
  (`recent_projects::open_remote_project` with the window as the
  requesting one): the new project opens first with the old project's
  saved workspace, and the old one goes only after that, and only when its
  unsaved changes come back (`remove_replaced_workspace`). An old project
  it keeps for unsaved changes that wouldn't come back
  (`session.restore_unsaved_buffers` off) leaves its saved workspace to the
  new one and saves no more (`Workspace::forget_database_id`,
  `test_a_dead_project_kept_for_unsaved_changes_leaves_its_saved_workspace`;
  before 2026-10-18 both saved into it and wrote over each other's layout
  and editors), and the project group's saved workspace is the new
  project's (`group_workspace_id` takes the first project of the group that
  has one; `test_a_project_group_saves_the_workspace_its_live_project_has`). It removes the
  old project only for the project this open made: a Cancel while the
  server starts opens none, and the old project stays, also next to an
  older one of the folder (before 2026-10-18 any other project of the
  folder counted as its replacement). A connection
  that fails shows Zed's "Failed to connect" dialog, and after Cancel the
  notice "Couldn't start Claude: opening the project again was cancelled";
  the old project stays. Before 2026-10-18 the sidebar removed the old project
  first, which dropped unsaved changes when `session.restore_unsaved_buffers`
  is off. Of two projects of one window that match the folder as well,
  `find_existing_workspace` takes the newer, so a click replaces the
  project that took the place of an older one, and not the older one
  `remove_replaced_workspace` kept for its unsaved changes (before
  2026-10-18 the older one was replaced again, and a third project of the
  folder opened). So does `workspace_for_paths`, which the project picker
  and the sidebar use: of two projects of the folder in one window, as a
  stale one kept for its unsaved changes next to the one that took its
  place, they find the newer, and the sidebar replaces a project only when
  that newest one has lost its connection
  (`test_the_newest_project_of_a_folder_is_found`). Before 2026-10-18 both windows came
  back with the same size and place, and closing one of them left the other
  out of the next restart; once each had a workspace of its own but the
  index was still there, a second window of the same SSH folder lost its
  saves and did not come back after a restart (both seen on the MacBook
  Pro, the second on 2026-10-18).
  `test_two_windows_of_a_session_keep_their_workspaces_of_one_folder` in
  `crates/workspace` covers the saved rows; the rest is checked by reading
  the code.
* Two windows of the same local folder each have a saved workspace of
  their own too: `Workspace::new_local_with_saved_workspace` (`new_local`
  calls it without an id) skips the folder's saved workspace when another
  window shows it or holds it for a project group, or another open of the
  folder is choosing it (`OpeningWorkspaces`, looked at again right before
  it chooses); a new window opened from a window (`OpenMode::NewWindow`)
  counts that window as another (before 2026-10-18 it took that window's
  saved workspace). It then takes another local row of the folder
  (`local_workspace_ids_for_roots` in `persistence.rs`, in the same order
  as for an SSH folder) or a new id; when its claim on the chosen row fails, as another window's save deleted it after it was read, it tries the folder's next row no window shows or holds before taking a new id, as an SSH project does (before 2026-10-18 it took a new id, and the window lost its editors and layout); restoring a window
  (`restore_multiworkspace`) passes the window's own saved workspace. So a
  session open in two windows of one local folder comes back in both, each
  window with its own size, place and tabs. A local project group you
  switch to opens with the saved workspace its window had for it
  (`find_or_create_local_workspace` with `take_saved_workspace_for(None, …)`),
  so after a restart two windows' groups of one folder don't swap layouts
  and Claude tabs. A group's saved workspace is the one of its own project,
  whose folders are the group's, for SSH and local groups
  (`is_project_of_group`: not a linked worktree's, nor one that took other
  folders since); one a project of the window has now isn't given out
  again. A saved workspace asked for by id is used only when its row has
  the host and the folders asked for, for SSH (`own_remote_workspace`, the
  folder's rows on the host, also of the last session) and local
  projects. `workspace_for_roots` takes the most recently saved row
  (`ORDER BY timestamp DESC`; before, any row)
  (`test_two_windows_of_a_local_folder_keep_their_workspaces` and
  `test_new_windows_of_a_local_folder_get_their_own_workspaces` in
  `crates/zed/src/zed.rs`). Before 2026-10-18 both windows got the
  workspace saved for the folder, so its session tabs came back in
  whichever window first had the folder, and its editor tabs and window
  position were those of the window that saved it last (found by reading
  the code on 2026-10-18).
* A host counts as connected while a project in any window of Zed is
  connected to it (`connected_on_host`, through the windows registered in the
  shared state). A window without a project there still shows the statuses,
  and a click opens the folder in that window.
* A background session shown in window 1 and clicked in window 2 opens a tab
  in window 2 too, which takes it over: the earlier one shows "watching"
  until Enter or a click on its row there takes it back.
* A local interactive session in window 1, clicked in window 2, gives "Runs
  in another window or app (pid N)".
* Two Macs on one SSH host show a background session one at a time: the Mac
  you click on takes it, and the other one watches. Closing the tab that
  shows it stops an idle session, as on Windows; a `claude attach` you
  started yourself on the host still keeps it running. A tab of a Zed built
  before 2026-10-23 runs `claude attach` as its script itself, so it is not
  recognized and both show the session as before (see the known gaps).

## The attach scripts

`remote::attach_command` runs `attach.sh` on Unix hosts from a file there,
and on Windows hosts first saves `attach.ps1` to `%TEMP%\zed-claude-attach.ps1`
(through stdin, as base64, with a byte order mark) and runs it with
PowerShell. Locally the sidebar writes `attach.sh` to
`$TMPDIR/zed-claude-preview/` and runs `sh <path> <args>` as the tab's
program (`local_attach_command`, since 2026-11-19; `env … sh <path> <args>`
with `zed-term`'s variables), as on a Unix host. The tab gets the
environment Zed read from your login shell in the session's folder, as the
PATH that finds `claude`: the one a task of Zed gets
(`Project::create_terminal_task`), read once for a folder and kept while
its project is open. Until then the sidebar typed ` sh '<path>' <args>`
into a new shell, as it still does for pi's script, a terminal's and a
preview's (the leading space keeps the command out of the history of
shells set to ignore such commands), and a Claude tab waited for that
shell to start (see "Background, no linked tab, local" in the click
table). A file a tab's shell runs or reads there (`attach.sh`, pi's and
the terminal's `attach.sh` in folders of their own, `preview.sh` and a
preview's conversation) stays as it is when it has the text already, and
another text comes as a new file that takes the name in one step
(`write_shell_file`, since 2026-11-19), so a shell that reads the file
meanwhile, as one still in a script from the Zed before an update, gets
the whole of one text. Before, every tab that opened wrote the file in
place, which empties it first: as Zed started with six tabs of this
machine, the shell of one read `attach.sh` while another tab wrote it,
found it empty or cut short, ran nothing and stayed a shell titled after
its folder, with the box under it, and the next quit didn't save that tab,
so it was gone for good (4 of 31 restarts on a test instance, once the
tab in front; 105 of 14.7 million reads of the file found it empty and one
found 16384 of its 18674 bytes, all 276 to 305 ms after Zed's start, when
the tabs type their commands;
`test_a_shell_reading_its_script_is_left_with_the_text_it_began`).
### Short command lines on SSH hosts

Every command Zed sends to a Unix SSH host is a few hundred bytes: the
sidebar's since 2026-11-25, Zed's own terminals, tasks, agents' adapters,
context servers and debug adapters since 2026-11-26. The environment of a
command goes in a file on the host, `~/.cache/zed-sidebar/env-<hash>`,
which runs its arguments with `exec env '<name>=<value>' … "$@"` as Zed's
command line did, and the command is `sh -c 'exec sh
"$HOME/.cache/zed-sidebar/env-<hash>" "$@"' sh <program> <args>`
(`RemoteClient::build_command_through_files` in `remote::host_files`; a
connection other than SSH, a Windows host and a command without an
environment take it on the command line as before). A sidebar tab's
program is its start script (`attach-claude`, `attach-pi`,
`attach-terminal`) from a file there as well, `sh -c 'exec sh
"$HOME/.cache/zed-sidebar/<script>-<hash>" "$@"' sh <args>`
(`remote::script_on_host`, with `zed-term`'s variables in an `env` in
front as before). A sidebar command that isn't a tab's (`remote::run`)
keeps its script on the command line or stdin, at most a few KB.

`RemoteClient::host_file` puts a file there through stdin, named by its
SHA-256, once for each host and text (its names and the time in this
Zed's memory; the commands that need a file while it goes there wait for
that one command), asks again after 10 minutes, in the background, which
touches the file, and files nobody touched for 7 days go; only your
account reads the folder.

Until then a tab's command carried the whole start script and every
variable of the folder's environment: 8 KB for a terminal, 25 KB for a
Claude tab, about 3 KB of it the environment, tokens and all, which any
program on the Mac saw in `ps`. OpenSSH on a Mac can't start a session over
a shared connection (`ControlMaster`) when its request ends just under a
multiple of 8 KB: the request fills the 8 KB socket to the connection
before the connection reads it, and the message that hands over the
terminal has no room left, so `ssh` ends with "mm_send_fd: sendmsg(0):
Message too long" (macOS has the sender's room shrink with what the other
end hasn't read; OpenSSH gives up on that error). On 2026-11-25 every new
terminal of the devbox's `~/Dev/zed` on the MacBook Pro failed so, five
times: its command had 8076 bytes, and a test command of that length over
the same connection failed 5 of 5 times, one of 8477 bytes (the tab's
`again` after it) none. On the Mac mini commands of 8041 to 8080, 16229 to
16241 and 24420 to 24459 bytes failed nearly every time, the others not.
The tab then said "This terminal ended while the connection was away", as
its `again` found no terminal that never started.
Zed's own commands carried about 3 KB of environment each, as the
adapter of Claude's agent panel did (3069 bytes on the Mac mini), short of
the first window only while the environment stayed small.
(`remote::host_files::tests::test_a_command_runs_its_script_and_environment_from_host_files`;
the click tests check that each tab's command line has under 1 KB.)

Arguments are checked before they reach a command line, here and
for an SSH host: only `new`, `new <name>` (the name of a session started
ahead, a UUID), `open <id>`, `open <id> take`, `open <id> again`, `open <id> reopen`, `open <id> back` and `fork <id>`,
with an id of at least 8 characters made of hex digits and `-`
(`remote::valid_script_args`).

On an SSH host the tab of a Claude session starts in the project's folder,
also for a session kept with one of the worktrees Claude made there
(`<project>/.claude/worktrees/<name>`, the folder the list has for it). The
sidebar names that worktree to the script, in `ZED_CLAUDE_FOLDER` through
the `env` in front of `sh -c` on a Unix host and as `-folder <base64>` on
a Windows host (`remote::attach_command`), and the script goes there first
while the folder is there, and leaves the variable out of what Claude gets
(since 2026-11-19; `test_click_on_each_state_of_an_ssh_session`,
`tests::attach_script::starts_a_session_in_its_worktree_while_that_is_there`).
A worktree removed since, as after a merge while its session idles in the
background, leaves the script in the project's folder, where `claude
attach` shows a running session as from anywhere and Claude finds one to
resume by its id (`test_a_session_of_a_removed_worktree_and_a_failing_tab`).
A tab that starts its `ssh` again after a dropped connection keeps the
variable its command had. The tab's command gets the environment Zed
reads for the project's folder, where it got the one for the worktree:
the two differ only on a host whose login shell sets variables by
folder, as with direnv, which the devbox's doesn't. Before, the sidebar asked the host whether the
worktree was there before every such tab (`remote::existing_folder`, a
command over the connection), and started the tab in the folder it found,
whose environment Zed's server was asked for as well, once for each
folder in a run of Zed. By the usage records the step from the terminal
panel to the tab took 233 ms at the middle for the click opens of
sessions kept with a worktree against 104 ms for the others on the
MacBook (14 and 41 opens) and 347 ms against 142 ms on the Mac mini (5 and
29); 19 of the 91 click opens on SSH hosts were of such sessions. On a
test instance whose host is 20 ms away (the loopback with 10 ms of delay
each way, 15 opens each of a session at work): 93 ms at the middle before,
of which the host's answer took 48 ms, against 44 ms for a session of the
project's folder, and 45 ms against 45 ms after, with no question to the
host; without the delay 29 ms against 16.5 ms before and 17 ms against 17
ms after (the tab closed and opened again through `zed claude`, the
steps from the usage record). Not measured on a Mac. The
box of such a tab asks for Claude's commands in the worktree and, when it
is gone, in the project's folder, in one command (see "Commands, mode and
model"). pi's and a terminal's scripts start where their tab does, so the
host is still asked about the worktree of a pi session or a terminal
(known gap 60).

`ready.sh` (`sh -c <ready.sh> sh <folder> <name> <limit> <zed-term's file>
<columns> <lines> <width> <height> <scrollback>`, through `env` with the
variables a Zed terminal sets) starts a session ahead of a click, on a
host over Zed's connection and on this machine as a command of Zed's own
(since 2026-11-19), see [New session and fork](#new-session-and-fork). It writes
`~/.cache/zed-claude/ready/<name>.starting`, runs `claude --bg`, writes the
job into `<name>` and prints `ready <job>`. Whoever renames `<name>` first
has the session: the tab's `attach.sh new <name>` (`take_ready`) to show
it, or the small program `ready.sh` leaves behind (`later`, `sh -c` with a
text of its own) to end it, after the limit or when the next one starts.
That program is not a fork of the script: `ps` shows a process's text, the
script's names `claude attach` and `attach.sh`, and the e2e scenarios tell
a tab's script by those words (six of them failed on 2026-11-13 while the
limit ran as a part of the script).

`attach.sh`:

* First it titles the terminal `claude`, the title the sidebar knows its
  tab by until Claude gives its own (`shows_attach_script`), so a tab whose
  session takes long to start in the background, as after a reboot of the
  host, keeps its link.
* It doesn't wait for the tab's size where `zed-term` keeps the session:
  a tab Zed hasn't drawn has a terminal of 0 by 0 (see "A preview or a
  session tab that opens behind another tab"), connects at once and gives
  its size once Zed draws it. What runs in the tab itself, `claude attach`
  without `zed-term`, tmux, or `claude` in a folder Claude Code doesn't
  trust, gives the tab's size to the session, so the script waits before
  it until the size is no longer `0 0` and stayed for 0.1 seconds
  (`wait_for_size`, polled every 0.1 s), as Zed sizes a tab in steps.
  Before 2026-11-06 it waited at the start until the terminal was 10 rows
  tall, Zed's stand-in being 6 rows, and then until the size stayed for 0.5
  seconds, which kept every tab behind others from connecting until you
  switched to it (before 2026-10-18 it waited at most 2 seconds for the 10
  rows, and the first step's size made the session change size 2 to 3 times
  as tabs opened, seen on Linux that day). `attach.ps1` still waits until
  the terminal is 10 rows tall on a Windows host (`$Host.UI.RawUI.WindowSize`,
  0.1 s then 0.5 s, "Waiting until this terminal is 10 rows or taller to
  show Claude." at the top of a cleared screen), as its tab keeps Zed's
  stand-in size until drawn; before 2026-10-18 a Windows tab behind others
  attached at the stand-in size.
* `new` and `fork <id>`: `claude --bg --dangerously-skip-permissions …`, then
  the title `claude <job id>`, which links the tab to the new session, and
  `claude attach <job>`. When Claude Code says the folder is not trusted, it
  runs `claude` in the terminal instead. When `claude --bg` fails otherwise
  (here and for `open <id>`), the script prints "Claude couldn't start in
  the background:" with Claude's output and ends with exit code 1.
* `open <id>`: looks for a registry file whose first `"sessionId"` is the
  session (the conversation the job shows now; a job that ran `/clear` lists
  the ones it showed before after it, as former names, whose text can hold
  any character, and a name with "]" broke the earlier match), and whose
  process is alive (on Linux the process start in `/proc/<pid>/stat` must match
  `procStart`; on macOS the process must not have started more than 5 seconds
  after the session).
  * A background session: `claude attach <job>`.
  * An interactive one in a tmux pane: joins that tmux session.
  * Another interactive one: prints "This session is running in another
    terminal. Quit Claude there, then open it again from the sidebar." and
    waits for Enter.
  * Not running, with `again` (a tab whose connection dropped starts its
    `ssh` again), when `claude agents --json --all` lists its job as
    `stopped`, which Claude Code does only after `claude stop`, or knows no
    job of it: prints "This session stopped while the connection was
    away. Open it again from the sidebar." and ends with 1. A job that only
    went down with the host, as in its daily reboot, starts again as below
    (before 2026-11-08 it stayed stopped too).
  * Not running: attaches to a stopped background job Claude Code still knows
    (found through `~/.claude/jobs/<job>/state.json`, which names the
    conversation the job shows now, or else through
    `claude agents --json --all`); or, when another job has the id this
    session would get, resumes it with `claude --resume` in the terminal; or
    starts it with `claude --bg --resume` and attaches. These checks ask
    `claude agents --json --all` once (`agents_list`; two or three times
    before 2026-11-13, each a start of Claude), and one `grep -l` finds the
    registry files and the job files that name the session (before, three
    programs for each registry file and one for each job file, 167 on the
    devbox): 0.5 s to 0.2 s there before a session that doesn't run starts.
    Before each of the three it titles the tab `claude (starting)`
    (`starts_claude`, since 2026-11-19), by which the tab's box says
    "Starting Claude…" (see "The message box"); the title lasts until the
    script's or Claude's next one, and counts as the script's own
    (`is_attach_title`). `attach.ps1` sets it once it knows the session
    doesn't run and the tab isn't one from last time; not run on a
    Windows host.
* `claude attach` runs as a job of its own (`set -m` when the terminal is
  the script's input), so it has the terminal and Zed reports `claude` as
  the tab's program, and the script goes on after it ends. With `take` the
  script first ends (SIGTERM) the `claude attach <job>` of the other Zed
  tabs, told by their parent process, the attach script (`sh
  …/.cache/zed-sidebar/attach-claude-<hash>` on an SSH host, `sh -c # Shows
  a Claude session…` from a Zed before 2026-11-25,
  `…/zed-claude-preview/attach.sh` here;
  `ps -ww -eo pid=,ppid=,args=`); without `take`, when such a tab shows the
  session, it watches first. When `claude attach` ends with 143 and
  `claude agents --json` still lists the job, another tab took it: the
  script watches (see "Another Zed tab takes the session over") and attaches
  with `take` again on Enter, which also starts a session stopped meanwhile.
  Any other exit, as 0 after Ctrl+Z, ends the script with its code.
* On an SSH host where the sidebar put its `zed-term` (since 2026-11-06),
  and on this machine when Zed carries a `zed-term` for it (macOS arm64,
  Linux; since 2026-11-06 in the afternoon, `terminal_driver::local_keeper_env`,
  `env … sh attach.sh …`, typed into the tab's shell until 2026-11-19 and
  the tab's program since; before, a tab here ran
  `claude attach` itself and ended with Zed's quit),
  a background session's `claude attach <job>` runs under it, the same
  keeper as a sidebar terminal's ([Terminals](#terminals)): `exec zed-term
  attach claude-<job> --new --kind claude --title <title> --pass-exit
  [--take] -- claude attach <job>` (`keeper_keeps`). The sidebar names the
  program in `ZED_TERM_KEEPER`, with the tab's ids in `ZED_TERM_INSTALL`,
  `ZED_TERM_PROCESS` and `ZED_TERM_TAB` and the scrollback in
  `ZED_TERM_SCROLLBACK`, through `env` in front of `sh -c`
  (`remote::attach_command`). Every Zed tab of the job, on any Mac,
  connects to that one `claude attach`: one shows it and gives it its
  size, the others watch a live read-only view titled `claude (watching)`
  with "Shown in another tab or on another Mac. Press Enter to show it
  here." in place of its last row (`Kind::watching_note` in `zed_term`,
  the same words as `attach.sh`'s and as a terminal's and pi's; the keeper
  cuts the line to the tab's width, and a tab narrower than its 68
  columns shows its last sentence, "Press Enter to show it here.",
  `snapshot::view`), which the tab keeps in view right above the box, as the box
  reads no input row in a tab that watches and says "Shown in another tab
  or Mac", with where that tab can be and what shows the session here in
  its tooltip (on 2026-11-06 the note was on the first row for a while,
  and the tab showed its bottom rows without it; found on the MacBook Air),
  and Enter, a
  click on the row (which sends Enter), a send, a mode change or Escape
  from the box takes it over; `take` becomes `--take`, and no script ends
  another tab's `claude attach` any more. `--pass-exit` ends the tab with
  the code `claude attach` ended with, so the tab closes or stays as
  before; a keeper gone without one ends the tab with 255, as a dropped
  connection does, so the tab starts its `ssh` again, which starts a
  keeper again. A tab that starts again, in place or as a new tab in place
  of a dead one, keeps its `ZED_TERM_TAB`, so the keeper drops the tab's
  old connection, which the host may hold for a minute and more, and the
  tab shows the session again when it showed it before. A job whose tmux
  server from before still runs goes on in it. `claude attach` goes on
  while every tab's connection is away; after 7 days with no tab connected
  the keeper ends it, and the job runs on. `COUNT_ATTACHED` counts the
  tabs connected to the keeper (its record's seventh line) in place of its
  `claude attach`, and skips the keeper's own processes, whose arguments
  end the same way.
* Without the sidebar's `zed-term` (and for a job whose tmux server
  started before), on an SSH host with tmux 3.4 or newer (`tmux -V` read
  as "3.4", "3.5a" or "next-3.6"; 3.4 is the first to pass links, OSC 8, on; a tab on this
  Mac without `zed-term`, as on an Intel Mac, which runs the script as the
  file `zed-claude-preview/attach.sh` and ends with Zed's quit, keeps one
  tab at a time as before), a background
  session's `claude attach` runs in a tmux server of the job's own
  (`tmux_keeps`, `keep`; since 2026-11-05), so every Zed tab of the job, on
  any Mac, attaches to the same `claude attach` and shows it live, and it
  goes on while a tab's connection is away; `take` and the watching screen
  aren't used then. The server's socket is
  `~/.cache/zed-claude/tmux/<job>` (outside `/tmp`, which a Mac host cleans
  after three days and the devbox after thirty), with the config
  `~/.cache/zed-claude/tmux/tmux.conf` the script writes each time, so the
  user's own tmux, its server and `~/.tmux.conf` are never touched, and one
  server ending takes only its own session with it: no prefix key and no
  key bindings in any table, no status line, `mouse off` (tmux passes
  Claude's own mouse modes on: 1000, 1002, 1003, 1006), `focus-events on`,
  `window-size latest` (the window takes the size of the client that
  attached, typed, sent a focus report or changed its size last, so the
  message box's size claims work as before), `set-titles` with the pane's
  title, `allow-passthrough`, `set-clipboard`, `extended-keys`, true color,
  links and synchronized output for `xterm*` terminals, and
  `screen-256color` where the host has no `tmux-256color` terminfo; every
  line is `-q`, so an option an older tmux lacks shows no error over the
  pane. `tmux -S <socket> -f <config> new-session -A -s main` starts the
  server with the tab's size or attaches to it. Its program, the keeper,
  titles the pane `claude` or `claude <job id>` first (tmux would title the
  tab with the host's name until Claude gives its own), runs `claude
  attach <job>` with `TMUX` unset, so Claude acts as in a plain terminal,
  and writes the code it ends with to `<socket>.status`, which the script
  ends with once its tmux client returns, as tmux itself ends with 0 also
  when the program failed; a server gone without a code, as when tmux was
  killed, ends the script with 255, the code of a dropped connection, so
  the tab starts its `ssh` again (see "SSH connection drops"). While a tab
  of the session exists, also on a Mac that sleeps overnight, `claude
  attach` stays, so Claude Code, which retires a background session that
  has had no attached terminal and no input for an hour, doesn't retire it,
  and the tab shows it again at once when its Mac connects again (as Rex
  keeps a terminal while its pane exists; since 2026-11-05, first build of
  that day: after 60 minutes); closing the last tab still stops an idle
  session (see "Closing a tab"). Only once no client was attached for 7
  days in a row (`ZED_CLAUDE_KEEP_UNWATCHED` seconds in the script's
  environment, for tests) the keeper ends `claude attach` (`kill-server`),
  as a Mac that never comes back would keep the session forever; checked
  with a 5 s limit on the devbox: the server went within 10 s of the drop,
  the job ran on, and `open <id> again` showed it in a new server, while
  with the default the server was still there 70 s after the drop. Each
  kept session holds its Claude process (280 to 520 MB on the devbox on
  2026-11-05) and its `claude attach` (about 100 MB). The script removes a
  stopped server's socket,
  and status files older than 30 days. Measured on the devbox on
  2026-11-04 with Claude Code 2.1.318: a tab that opened after the first
  tab's client was killed (as a dropped `ssh` ends it) showed Claude's
  screen with the text typed before in 0.5 s, key echo 2.8 ms, two tabs of
  40x120 and 30x90 both drew and the size followed the one that typed,
  Stop ended both tabs with 0.

`attach.ps1` does the same on Windows, without the tmux join and without
`take`; it too titles the terminal `claude` at its start, so a tab whose
session takes long to start in the background keeps its link there too, and
`claude <job id>` before it attaches a new or forked session. For a session
running in another terminal it says "This session is running in another
terminal on the host. Quit Claude there, then open it again from the
sidebar." and closes on any key. After `claude attach` returns while the
session still runs, another terminal took it over: the script shows the
conversation and status with the title `claude (watching)` and attaches again
when you press Enter.

The preview script (`PREVIEW_SCRIPT` in `preview.rs`, run with `zsh -f`)
shows the laid out conversation, reads a message (pasted images become `@`
mentions of copies under `zed-claude-preview/images`), and then follows the
same order as `open <id>` for a session that is not running, passing the
message to Claude.

## The list

`rebuild_entries` builds the rows; it runs on every store change, every
change to the shared lists, and every change to the window's projects.

The sidebar is drawn with every frame of its window, as Zed's own sidebar
is: a key typed in a terminal, a line Claude prints and each blink of a
cursor run its `render`. The rows are a view of
their own (`SessionRows`) that GPUI keeps from the frame before (a cached
view, as Zed's panels are), so such a frame draws the header, the bottom
bar, the copy of the header at the top and the scrollbar again and takes
the rows as they were. The scrollbar is drawn after the header's copy,
which would cover its top 37 px and take the clicks there (it was inside
the rows' view for a day, found in review on 2026-11-13), and a drag of
its thumb tells the rows' view to draw again (`tracked_entity`; without
it the rows stood still under a moving thumb until something else drew
them, found in the second review that day and seen in a test window). Before 2026-11-13 it drew every row again: with a busy list a frame
for something else took 1.6 ms, and 0.2 ms with the sidebar closed; now
0.5 ms (`perf_busy_day`). The rows are drawn again when the sidebar is
notified (`observe_self`; every change of its state notifies it), when
what `render` works out for them each frame changes (`RowInputs`: whether
the list has the keys, whether the window is active, the window's current
project with its host, the opened session; these show one frame later), when
the list scrolls or a row is hovered (GPUI notifies the view they are
drawn in), for the rows' animations (one timer for all of them, see
"Animations that go on" below), and every 30 seconds for the ages rows show
(`AGES_INTERVAL`).
A change of the sidebar's state that should show on a row and doesn't
notify the sidebar would leave the row as it was until the next of these.

A draw of the rows and a rebuild of the list copy no text of a
conversation and look nothing up that the rebuild or the frame already has
(since 2026-11-18, after an audit of the code with the two Macs' usage
records):

* A session keeps the last 100 messages you typed, for the box's history,
  and Claude's last reply, for Copilot (`SessionStats::prompts`,
  `last_reply`). Both are shared values, as `search_text` is, so a copy of
  a session copies about ten short strings. The store copies every session
  when it joins its lists (`merge`, on each change of a status, each read
  of a host and each growth of a working session's transcript), and
  `rebuild_entries` copies every session twice. Before, each copy took the
  messages and the reply along: 8.6 MB for the 269 transcripts last used
  on the devbox (`the_joined_list_shares_a_sessions_messages`,
  `test_rows_share_a_sessions_messages_with_the_store`).
* A row's click and its right-click menu take the session's id and look
  the session up when they run (`listed_session`). Before, every row
  copied its session twice with every frame, one for each.
* The line a search found a session by is made with the list (see "Search
  matches" below). Before, every row looked for it with every frame.
* A row is in the current project when the header above it is the
  project in front (`in_current_project`, from `RowInputs`). Before, every
  row asked the workspace for its folders with every frame, and `render`
  worked out the session of the tab in front twice a frame, which looks
  through the host's running sessions when a plain terminal tab of an SSH
  project is in front.

`perf_busy_day` (see [Tests](#tests)) on the build instance, before and
after: the rows drawn in one second with 8 sessions working 270 times
(0.52 s of work) and 30 times (0.05 s); a change in the store with the
rebuild and the draw after it 9.8 ms and 2.9 ms; a rebuild and a draw
6.9 ms and 2.3 ms; a draw 1.9 ms and 1.5 ms, of which the sidebar's own
work on the rows is 0.3 ms and the rest GPUI's layout and paint of the
rows and of the window; the first letter of a search 19 ms and 7 ms; a draw
of the 42 rows a project's name finds 4.6 ms and 2.1 ms. A frame for
something else in the window stays at 0.5 ms. These are the times of runs
while the instance did little else; with other builds running there they
were up to a fifth longer. They were not measured on a Mac. A row still
makes the lines of its tooltip with every frame: making them when the
tooltip shows changed a draw by less than two runs differ, and was left
out.

* Projects are grouped by project folder: a session in
  `<project>/.claude/worktrees/<name>` belongs to `<project>`. The same path
  on two hosts is two projects, and only the one in front of the window has
  the current project's background and accent icon (`is_current_project`
  compares the host and the folder; until 2026-11-18 only the folder, so
  both had them; the usage records of both Macs had no path on two hosts
  yet, found by reading the code,
  `test_a_path_on_two_machines_is_the_current_project_on_one`).
* Projects go under a title for their machine (since 2026-11-04,
  `test_projects_go_under_a_title_for_their_machine`): the SSH host's name
  with a dot for the connection (green connected, amber connecting, gray
  otherwise; while it isn't connected the title says why, as
  "devbox (connecting…)", with the details in its tooltip), and "This Mac"
  ("This Computer" off macOS) for this machine. The machines come in the
  order their first project comes; within a machine the order below stays.
  A click on the title folds the machine's projects into it, and the next
  one shows them again (since 2026-11-13, `toggle_machine`,
  `collapsed_machines`, saved with the window; the user asked for it on
  that day): the folded title shows a chevron, at its right end the most
  urgent badge of the sessions that need you with their number, or else the
  working badge while one of them works, and "N projects", the projects it
  would show unfolded (`Entry::Machine`). The sessions you pinned, running
  or stopped, stay in
  the list, as rows right under the folded title without their project's
  header or the background of the project in front, in the order they
  have unfolded; Left on one goes to the title (the user asked for it
  after the first build, 2026-11-13,
  `test_a_pinned_session_stays_under_a_folded_machine`; a pinned project
  folds with the others, and a fork of a pinned session shows only when
  it is pinned itself). It folds also while only running
  sessions show, where a project's own fold does nothing; a search shows
  every machine's projects, and a fold made during one would only show up
  later, so a click does nothing then. Under the pointer an unfolded title
  shows a chevron. The title is no row to stop on for Up and Down unless it
  is folded (`test_a_machine_title_folds_its_projects`, `machine_fold` in
  `panel_scenarios.py`). A project header shows
  no host any more (before, an SSH header named its host, and with project
  icons a project's machine couldn't be told, 2026-11-03,
  `test_headers_leave_the_host_to_the_machine_title`); a folder whose name
  another folder of the same machine has shows its parent folder. The
  icon's tooltip names the host and the folder.
* Order: pinned projects first, then your order (`project_order`, which you
  change by dragging headers). New projects go to the top. A project that
  isn't pinned, has no pinned session, runs no session, isn't open in this
  window and had no new session for 14 days (`PROJECT_SHOWN_FOR`) goes under the "Older Projects
  (N)" row at the end of its machine's projects, which folds them; a click
  or Enter on it shows them below it in the same order, until Zed restarts,
  each machine's row on its own (`older_expanded`). A search shows
  them in their places (`test_projects_idle_for_fourteen_days_fold_into_older_projects`).
  The rule is off in tests (`fold_old`), whose sessions are from 1970.
* Scratch folders (`is_scratch_folder`: under `/tmp`, `/private/tmp`,
  `/var/folders`, `/private/var/folders`, or a Claude Code job's
  `.claude/jobs/<id>/tmp`, on any host) show only while a session runs
  there, a session there is pinned (since 2026-11-19, as a pinned session
  stays when it stops) or a project of a window has them open (each sidebar notes its
  window's folders in `open_folders`), right below the pinned projects, and never go into
  `project_order` (also not when you drag their header); Zed drops those
  saved before 2026-11-02 when it starts (`drop_scratch_folders`,
  `test_scratch_folders_show_only_while_a_session_runs`,
  `test_saved_scratch_folders_are_dropped_on_start`). Rows that come
  above the top of the view push it down, so it keeps showing what it did,
  except while the list is at its very top: there it stays at the top, so
  rows that come at its start, such as a project added at the top, show
  (before 2026-10-18 the new project's header was out of view above). When
  one rebuild changes rows above the top of the view and below it, as when
  two sessions end in one list, the
  row at the top of the view stays there at the same offset (before
  2026-11-13 the list went to the first changed row, which could be the
  very top; `test_the_top_row_stays_through_a_rebuild`).
  Folders open in
  the window without sessions show below the pinned ones. A project
  without a folder, whose window Zed titles "empty project", is the home
  folder's project of this machine (since 2026-11-13, `local_root`): its
  header reads "~" (`project_name`), its terminals and sessions start in
  the home folder, and a click on a session there opens such a project
  rather than the home folder as a folder, which Zed would read in full.
  Before, it had no header, and nothing in it was listed
  (`test_a_project_without_a_folder_is_the_home_folders`). The project a
  new window shows only while it connects to its host is none
  (`recent_projects::is_connecting_stand_in`). While only running sessions
  show, the project in front of the window keeps its header also with no
  session running, so that a session or a terminal can start there
  (`front_project`, since 2026-11-13; before, a folder you just opened had
  no header and no button,
  `test_the_project_in_front_keeps_its_header_with_only_running_on`).
  "Sort by Recent
  Use" orders projects, and the sessions in each, by the latest session
  change instead, and turns off dragging. A header drops only on a project
  of its own machine (`DraggedProject::host`).
* Within a project: pinned sessions, then running ones in the order they
  started, then earlier ones. Two earlier sessions show (three when exactly
  three exist), the rest behind "Show N more", and only those with a new
  message in the last 3 days (`HISTORY_SHOWN_FOR`,
  `test_history_older_than_three_days_goes_behind_show_more`). Running
  sessions always show. The earlier ones, with "Show N more", show only in
  a search since 2026-11-16, when the list came to show running sessions
  alone (see below). A session you pinned stays when it stops, whether
  you stopped it or it stopped as its tab closed (since 2026-11-19, the
  user's decision of that day: you pin a session to have it at hand): its
  row keeps its place at the top of its project and its pin, and is drawn
  as a stopped row is in a search, one line with a dimmed title, no badge
  and no Stop button; a click starts it again as from a search, and
  "Unpin Session" in its menu lets it go from the list. The pinned rows of
  a project keep their order among themselves whether they run or not
  (the order their sessions were made in, or of their latest change with
  "Sort by Recent Use"), also among the sessions a host not read ran
  last: for some hours of that day a stopped one went below the pinned
  ones that run, and back up as a click started it again, under the
  pointer. The rule holds for every session that has a pin, so one pinned
  earlier that stopped since, and was out of the list from 2026-11-16,
  is back with it unless it is hidden (see the known gaps for how many).
  Its project keeps
  its header for it, also a scratch folder, and under a folded machine it
  stays with the other pinned rows. From 2026-11-16 until then it left the
  list with its pin as it stopped, and only a search found it, while this
  section said "Running and pinned sessions always show", from the time
  of the button that showed every session (seen on a test instance on
  2026-11-18; `rebuild_entries`,
  `test_a_pinned_session_stays_in_the_list_when_it_stops`).
* A session that needs you (asking for permission, asking a question,
  waiting for your reply, stopped with an error you haven't seen, finished
  while you were away) shows in its project alone, with its badge, tint
  and pulse, and its project's header shows the most urgent badge of its
  sessions with their number, also while the project is folded
  (`test_a_session_that_needs_you_is_listed_once_in_its_project`). ⌥⌘U
  opens these sessions one after the other (`waiting_order`: permission
  and questions first, then replies, errors and finished ones, the longest
  wait first in each). From 2026-11-02 to 2026-11-13 a "Needs You" block
  above the projects listed them a second time, with rules that held its
  rows still under the pointer and let new rows slide in; the user had the
  block removed on 2026-11-13 ("remove the need you section"), and those
  rules went with it.
* The opened session is a two-line card with an accent border: the badge and
  what Claude is doing, or the last prompt. It is as wide as the rows around
  it, with its title where theirs are; the keyboard ring around it reaches
  2 px into the list's margin for that (on 2026-11-02 the card sat 2 px inside
  the tinted running rows,
  `test_the_opened_card_lines_up_with_the_rows_around_it`). The row you open
  grows into its card and the card before it shrinks back within about
  150 ms (`ROW_HEIGHT_SPRING`, a spring without overshoot around each
  session's row), so the rows between the two glide to their places; they
  jumped 22 px before 2026-11-12. A row that comes into view, or one whose
  second line a search adds, is at its height at once, and with Zed's
  `reduce_motion` so is every row. At rest the box around a row sets no
  height and clips nothing (the same test checks the heights, 46 and
  28 px; frame by frame with `rec.py`, see [Tests](#tests)). Every other session is one line
  (since 2026-11-02; running ones were cards before): a running one has its
  badge in front of the title and, in place of the turn count, how long it
  has been in its state ("12m"; nothing while it works); what its card's
  second line said comes right below the title in its tooltip, unless a
  line after it says the same (`tooltip_second_line`, since 2026-11-19):
  the status line, where the card has only the badge's own words (the
  tooltip had "Finished while you were away" twice, or "Asking you a
  question" and then "Asking you a question · 2m"), or the "Last prompt"
  line, where the card shows the last prompt (an idle row's tooltip had
  "› say only UNSEEN" and, two lines down, "Last prompt: say only
  UNSEEN"; `test_second_lines_of_turn_ends`). The "Last prompt" line
  has the prompt as long as a session keeps it, 200 characters
  (`stats_lines`, `one_line_title`): it had the first 80, and with the
  other line gone the rest of a longer prompt showed nowhere on an idle
  row (`test_stats_lines`). So the line under the title now shows
  what Claude is doing, what it waits for or asks, how a turn failed, or
  when it goes on by itself. A running row that
  needs you or has a mark keeps its tint. Rows that need you pulse slowly,
  except the opened card and the keyboard row, which hold still so they stay
  readable; the pulse has the row's own color, red for a session that
  stopped with an error (amber before 2026-11-13, which changed to red
  when the keyboard row came to it), and is drawn 10 times a second
  (`PULSE_FPS`; 30 before, for the same look). A row that holds still asks
  for no frames: until 2026-11-18 the opened row and the keyboard row kept
  the pulse's timer, and all the rows were drawn 10 times a second while
  you read a question
  (`test_a_row_that_holds_still_asks_for_no_frames`). A stopped row whose turns
  aren't known, as in an SSH host's list of earlier sessions, shows when it
  last changed in their place ("3d"; nothing before 2026-11-13). While the
  mouse button is down on a row, a project header, a
  "Show more" row or a row of the Ctrl-Tab switcher, it is as dark as the
  opened row under the pointer, so a click shows before its tab (`.active`,
  since 2026-11-13). A session's row shows a gray spinner in its badge's
  place while its tab is on its way (in `opening`, not yet in `opened`, and
  with no tab linked yet; `test_home_skips_headings_and_an_opening_row_spins`):
  a stopped session's row, and since 2026-11-18 also a running one's once
  the click made it the opened card, whose badge is on its second line.
  Before, a running session's row showed nothing between the click and its
  tab, which takes 0.2 to 1 s when the session's project has to open first
  (58 of 91 clicks on SSH sessions without a tab on the two Macs in six
  days; up to 9.6 s). A running row that isn't the opened card, as after a
  later click on another row, keeps its badge. A tab that is there and
  waits for Zed to draw it, as a preview from last time behind another tab,
  isn't on its way, so its row doesn't spin for as long as it waits. A row that needs
  you is the same element in a window that is active and in one that isn't
  (the pulse's box is there in both), so the click that brings the window
  to the front opens the row; before 2026-11-13 the button went down on the
  row outside the box and came up on the one inside it, and nothing opened
  (`test_a_click_that_brings_the_window_to_the_front_opens_the_row`).
  A running SSH session takes its title from the end of its transcript as
  soon as Claude writes it there, and says "Waiting for your first message"
  until its first prompt, once that end has been read. Its turn count shows only while its whole
  transcript fits in the 64 KB that are read.
* **Forks under their original** (since 2026-11-03): a fork goes right
  below the session it was forked from, or the nearest one up the chain of
  originals, when that one is among the project's rows; the original stays
  where it is, and so do the other rows (`nest_forks`). Which rows show,
  and "Show N more", is as before; a running fork whose original stopped
  goes down with it among the stopped ones. A fork none of whose originals
  up the chain is listed (hidden, stopped with "only running" on, under
  "Show N more", gone) stays where it was, as before. Originals that lead
  back to a fork, which only broken transcripts give, leave the first of
  them where it was. A pinned fork stays with the pinned
  rows unless its original is pinned too. Forks of forks go one level
  further, at most three (`MAX_FORK_DEPTH`). The badge stays in the left
  column; the title moves right by the badge column and its gap
  (`FORK_INDENT_REMS`, 1.25 rem) per level, behind a rounded corner that
  starts under the first letter of the title above (`fork_corner`), and
  drops " (fork)" (`nested_title`); the tab's title keeps it, and so do
  the Ctrl-Tab switcher and a fork that isn't nested (a search
  for "fork" still finds a nested one, whose row then shows no match). A fork's
  tooltip names its original ("Forked from “Kiwi”") when that is listed
  anywhere (`test_nest_forks`, `test_a_fork_is_listed_under_its_original`,
  `test_a_fork_is_marked_on_an_ssh_host`; end to end on 2026-11-03 with
  Claude Code 2.1.316 on a temporary EC2: a fork from a row while a second
  session ran went right under its original, local and over SSH, also after
  a restart with the sidebar's own record of the fork removed).
* A message Claude dropped, as when you stop it before it answers and the
  box takes the message back, or with /rewind, stays in the transcript; the
  message you write next follows the same record as the dropped one
  (`parentUuid`). The turn count and the last prompt then leave out the
  dropped message and the turns after it, and so does a preview; Claude no
  longer shows them either. A message dropped with nothing written after it
  still counts.
* Badges: blue spinner while working, amber triangle for permission, amber
  question mark for a question, amber speech bubble for waiting for your
  reply, red cross for stopped with an error, pink dot for finished while
  you were away (the last three until you saw them), terminal icon for a
  background command, clock for a session that waits to go on by itself
  after a ScheduleWakeup ("Goes on by itself at 07:00"), gray ring for
  idle. A project header shows the most urgent badge of its sessions. A dialog of
  Claude's own, such as the model picker you opened from the box (the
  registry says `"waitingFor": "dialog open"`), counts as idle; questions
  say `"input needed"`.
* Projects you use often get an icon in place of the folder or server
  icon (`project_icons.rs`, since 2026-11-02): a pinned project, or one
  with sessions on 3 different days of the last 14 (the days sessions
  started and last changed on; ten sessions on one afternoon are one day).
  It is made once a session there has a title, as an empty folder tells
  nothing: one request at a time for the whole app, `claude -p
  --no-session-persistence --model sonnet` in the project's folder with
  the hooks and MCP servers off and only reading tools, given the folder's
  name and up to 12 session titles. Claude answers `FILE <path>` for the
  project's own icon (a .svg, .png or .ico made for it, not a framework's
  default one nor one of a copied project), which is copied, or draws a
  16 px SVG. Icons are files in `~/.claude/project-icons` on the project's
  machine, so both Macs show the ones on the devbox; each machine's folder
  is read once its first project connects (again 5 minutes after a failed
  read), and before asking, the host checks for a file another Mac saved.
  A project is asked about at most once per Zed run. When Claude answers
  with nothing that can be shown (no SVG, a file that isn't a plain file
  inside the project after following links, an image that doesn't
  decode), the machine notes `<folder>.failed` and no Mac asks again for 7
  days; when Claude doesn't answer, as when the connection dropped, the
  240 s ran out or the window's project the request ran through went away
  (`entity released`, seen on the MacBook on 2026-11-02 right after the
  restart), it is tried again after 5 minutes, up to 3 times while Zed
  runs, and the next start of Zed asks again
  (`test_an_unanswered_request_waits_before_the_next_try`). A drawing took
  14 to 105 s on 2026-11-02; the first start of the MacBook with icons made
  7 in about 3 minutes. An SVG wins over a PNG and that over an ICO of the
  same project. An icon that doesn't decode later shows the folder or
  server icon. An icon stays when the project is used less later. Windows hosts get none yet; tests don't ask
  (`icons_on`; the rules: `test_a_project_is_used_often_after_three_days_in_two_weeks`,
  `test_parse_answer`). Measured on 2026-11-02: 8 of the 15 recent devbox
  projects count as used often; a search of the folders alone found the
  right icon for 3 and a wrong one for 3 (a framework's default, a copied
  Zed, a white icon).
* Animations that go on (the spinner, at most 30 frames a second, and the
  pulse of rows that need you, 10) play only while the window is the active
  one; the short one of a row's height plays in any window. Every
  frame of them redraws the whole window, so a Zed behind another app kept
  drawing 30 frames a second while any session worked (2026-10-16). In a
  window that isn't active the spinner holds still and a row that needs you
  shows a fixed tint; status changes still show at once. Checked end to end
  on 2026-10-16: with a session working, 135 frames in 10 s while Zed was
  active, 0 while another window had the focus. One timer of the sidebar
  draws the rows again for all of them (`row_animation`, since 2026-11-18):
  a row that animates asks for the next frame as it is drawn, the earliest
  one asked for is kept, and the spinner's angle and the pulse's tint come
  from the sidebar's own clock, so all spinners point the same way and all
  pulses go up together. However many sessions work, the rows are drawn at
  most 30 times a second for them
  (`test_rows_that_animate_share_one_timer`: 31 draws in a second of the
  test's clock with three sessions working, in a test window, which draws
  at once, so the count there is the same for a timer that runs from each
  draw; the test also checks that the timer is due at one of the fixed
  moments, with the first spinner coming 7 ms after them). The timer runs to fixed
  moments, a thirtieth of a second apart for the spinner and a tenth for
  the pulse, counted from when the sidebar's animations began
  (`until_next_row_frame`, since 2026-11-19), and the rows are drawn with
  the screen's first frame after each: 30 times a second on a 60 Hz
  screen, with every second frame, and on a 120 Hz one, with every fourth,
  a step of 6 degrees of the spinner's turn of 2 s
  (`test_spinners_turn_thirty_times_a_second_on_a_screen`, which plays the
  timer against a screen's frames; in a recording of a Zed on a Linux test
  instance, whose screen has 60 frames a second, the badge of a working
  session changed 30.3 times a second, and 21.3 times with the build
  before, 2026-11-19; not measured on a Mac). From 2026-11-18
  until then the timer ran a thirtieth of a second from each draw, and the
  wait for the screen's frame came on top of every step: the spinner moved
  with every third frame of a 60 Hz screen, 20 times a second, and with
  every fifth of a 120 Hz one, 24 times, as one spinner alone had done
  before, while two or more sessions working had given 40 to 120 draws a
  second before 2026-11-18, their timers falling on different frames, so
  the spinners turned less smoothly than they had. Before, each spinner and each
  pulsing row was a GPUI animation with a frame limit (`with_max_fps`),
  which gives every element a timer of its own that starts with the frame
  the element came into the list and draws the whole view again: each
  session that began to work at another time added up to 30 draws a second
  (3 sessions 91 draws a second in a test, 8 sessions 270; in the app the
  display's rate is the limit). In the usage records of 2026-11 two or more
  sessions worked 39% of the time the user was at the Mac mini and 68% at
  the MacBook Pro. The Ctrl-Tab switcher's spinners are still GPUI
  animations with a timer each, which runs from each draw (20 and 24
  turns a second by the same reckoning); it shows for a moment.
* While you scroll through a project's sessions, its header stays at the top
  of the list: a copy drawn over the list, which shows once the header itself
  reaches the top (a group's gap and divider are above its header, except
  for the first project of a machine, right under its title; a copy shown
  earlier left the header's lower half under it, 2026-10-17). The next
  header, "Older Projects" row or machine title pushes it out.
* Only running sessions show, and a search finds the stopped ones too
  (`only_running`, always on since 2026-11-16). Until then a header
  button showed every session, saved with the window since 2026-11-02;
  the Mac mini's usage record had it turned off 9 times in 4 days, each
  time for 1 to 89 s but once, mostly to open a session the list left
  out: a stopped one, or one that ran on a host whose list wasn't read
  (see "Merging"). Folding projects and the "Older Projects" row belonged
  to that view and don't show any more.
* Header buttons: show hidden sessions (hidden
  sessions and the sessions of hidden projects show dimmed), sort by recent
  use, Add Project, Add Remote Project. Under the pointer a project's
  header shows "+" for a new Claude session, and a running session's row
  whose host is connected shows Stop where its time is; a stopped row
  shows no button. A pinned row or header keeps its pin mark under the
  pointer. Until 2026-11-13 the header also showed search in project,
  pin, hide and Close Project there, and a row pin, fork and hide; the
  user had them taken out once the right-click menu had them, with Stop
  staying one click away. Until 2026-11-15 the header also showed a
  button for each other agent installed, ">_" for a terminal and π for
  pi, left of "+"; the user had them taken out too, and they are in the
  menu (`test_a_row_under_the_pointer_shows_stop_alone`). A
  right click on a session's row or on a
  project's header opens a menu (since 2026-11-13; Zed's `ContextMenu`),
  now the only place for most of what it lists: for a
  session Pin, Fork (not for a session without a title of its own: a
  row titled "New session", a running session with neither a prompt nor
  a name yet, or a fork before its first message), Hide, Stop while running
  and connected, and Copy Session ID; for a project New
  Claude Session, one entry for each other agent installed, Search in
  Project, Pin, Hide, Close Project while the project is open in this
  window, and Copy Path. While such a menu is
  open the rows show no tooltip (`row_menu`), as the pointer stays on the
  row beside its menu and the tooltip came up over the entries. A row you
  clicked shows none either until the pointer leaves it (`clicked_row`,
  since 2026-11-19): GPUI lets a tooltip that waits to show come also after
  a click, so with the pointer left where it clicked, the row's tooltip
  came up a second after the pointer had come to the row, over the left
  160 px of the session the click had just opened, telling what the tab
  tells (0.4 s after a click that came 0.6 s after the pointer, on a test
  instance on 2026-11-18;
  `test_a_clicked_row_shows_no_tooltip_until_the_pointer_leaves`). A box
  around the row tells when the pointer leaves it; it takes no click and
  ignores the keys (`HoverListenerMode::InputModalityIndependent`). The
  first version went by the hover of the row itself
  (`set_hovered_entry`), which GPUI also ends and starts while the
  pointer stays on the row: for a move with the button down, as in most
  clicks by hand, after any key, as the first one of a message, and anew
  when the row loses its mark and is another element. Each took the
  click's mark off, and the tooltip came a second after the next move of
  the pointer on the row (found by reading the code on 2026-11-19; the
  test's clicks had no move between press and release). A menu
  whose row leaves the list closes with it (`rebuild_entries` dismisses
  it; `test_a_rows_menu_counts_as_open_until_it_goes`): its trigger is
  gone, so nothing else would close it, and the rows would stay without
  tooltips (the test fails without that code: the menu's own subscription
  keeps it alive). It closes after the update that rebuilt the list
  (`cx.defer`): an entry picked with Enter runs inside the menu's own
  update, where closing the menu at once would panic, as "Search in
  Project" on a project without sessions did until the second review of
  2026-11-13. The menu closes too once the list is somewhere else than
  when the menu opened, with the wheel event that scrolled it, as its row
  could scroll out of what is drawn; a wheel event that moves nothing
  leaves it, as a trackpad sends those when two fingers come down or
  lift, around the very click that opens the menu (`OpenMenu::scrolled`).
  Hiding a
  session or a project says so in a toast with an Undo button, unless
  hidden sessions show anyway (`show_undo_toast`; before, the way back was
  the header's eye button and finding the dimmed row;
  `test_hiding_tells_and_a_search_marks_the_row_enter_opens`). Each
  hidden session or project has a toast of its own for 5 seconds, and
  Undo only brings back what is still hidden. A session hidden again
  within the 5 seconds of its first toast loses the second one when the
  first one's time is up. A
  project's name has the tooltip of its icon, the host and the folder, as
  the buttons under the pointer can cut the name short; a project's own
  icon is as wide in the row as the folder icon, so every project's name
  starts where the titles do (2 px further right before 2026-11-13).
* Search matches the folder name, the title as the row shows it
  (`shown_title`: a fork before its first message goes by its
  original's), the last prompt and every
  prompt you typed; a session found through a prompt shows that prompt.
  The line to show is made with the list (`snippets`): the first line of
  the session's prompts that has the text, found in their lower case copy,
  which the search keeps anyway (`matching_line`), or else the prompt its
  host found, or the last prompt. Until 2026-11-18 every row looked for
  its line each time it was drawn, letter by letter through all of its
  session's prompts (0.4 ms for the 100 KB a long session has), and rows
  are drawn again as the pointer moves, the list scrolls and a spinner
  turns; a search for a project's name, which lists sessions with no match
  in their prompts, was the slowest
  (`test_a_search_notes_the_prompt_each_row_was_found_by`,
  `test_matching_line`).
  While you type, the first match has the keyboard row's ring, as Enter
  opens it (`first_session`; no row was marked before 2026-11-13), and an
  X at the end of the search row clears the text. A click on the box
  while it is empty and the list isn't limited to a project opens the
  search window instead (since 2026-11-22, see
  [The search window](#the-search-window)); a box with text, or one of a
  list limited to a project, takes the click as before, and Escape in the
  list and "Search in Project" still put the keys into the box
  (`test_the_search_window_opens_by_its_action_and_by_a_click_on_the_empty_box`). What an input method
  hasn't confirmed yet is left out of the search text (`search_text`,
  since 2026-11-18): Zed's editor holds that text too, as the input method
  shows it, and a Chinese one shows the letters typed so far with its own
  marks between them ("s't", "s'ta" on the way to "sta"), which matched
  no session, so each key emptied the list until the word was confirmed
  (14 search events on the two Macs from 2026-11-13 to 2026-11-18, each
  with 0 sessions shown, as on the Mac mini on 2026-11-18 at 19:47:44),
  and after 300 ms the hosts were searched for it. The list now stays as
  it is while you type such a word and searches once it is confirmed; a
  key that leaves the search text as it was searches nothing
  (`test_a_search_leaves_out_what_an_input_method_hasnt_confirmed`). The
  sidebar looks at the search text whenever the search box changes
  (`cx.observe`, since 2026-11-19), which includes a word that counts as
  confirmed without an edit, as when the input method only takes its marks
  off (`Editor::unmark_text`): from 2026-11-18 it looked only after an
  edit, and the list would have kept the search from before until
  something else rebuilt it. Found by reading the code; whether macOS ends
  a word that way, as on a switch of the input source, was not tried on a
  Mac. On
  SSH hosts other than Windows, 300 ms after you stop typing (two characters
  or more) the sidebar searches the transcripts of this window's SSH
  folders, of the other folders listed on their hosts, and of the folders
  where a session runs there, for prompts you typed (`search_prompts`),
  with one command for each host: one `grep` for each folder finds the
  transcripts that have the text at all, and only those are read for a
  prompt you typed (since 2026-11-19, `test_search_prompts_script`).
  Since 2026-11-22 such a transcript is read by one `grep` for the records
  you typed and Claude's, one for those of them with the text in a
  message, and one `awk` that keeps the first of them you typed: until
  then the first record you typed that had the text
  anywhere was taken, also in the folder's path, which every record
  names, so a session of a folder named "tmp" counted for "tmp" by its
  first message, whatever it said
  (`test_search_prompts_script_finds_the_text_of_messages`; the same
  script reads Claude's answers for the search window). A message you
  sent while Claude worked, which Claude took into that turn, counts as
  one you typed since the same day, and a text with a quote, a backslash
  or a tab is found. Since that day too, a host that has this Zed's
  `zed-term` is searched through the index that program keeps of the
  host's transcripts, and the script is for the hosts without it: on the
  user's devbox the script took about a minute for any text (see
  [The search window](#the-search-window)).
  Before, each folder had a command of its own, one after the other, with
  four programs for every transcript, and the matches showed when the last
  one was back: with the 15 folders of the test host (300 earlier sessions,
  163 MB of transcripts) 15 commands and about 1370 processes, and the
  host's matches 0.82 to 0.89 s after the last key; now 0.51 to 0.58 s, of
  which 0.3 s is the wait for the typing to stop (the list's rows by
  `zed claude rows`: 0.45 to 0.52 s). `xargs` hands a folder's
  transcripts to as many `grep`s as their paths need. For a day all the
  paths of a folder and its worktrees were on one command line, and a
  folder whose paths were longer than the system allows (2 MB on Linux,
  1 MB on macOS) started no `grep` and showed no match and no error:
  26000 transcripts in a test, where the devbox's largest folder has
  about 880 with 120 KB of paths
  (`test_search_prompts_script_reads_more_transcripts_than_a_command_line_holds`).
  The script writes an empty line before each folder, so that the script
  of a search the next key replaced ends there. Zed ends the `ssh` of
  such a search, which the script on the host learns only when it writes,
  and it wrote only for a match: for a day it went on to read every
  folder of the host, once for each pause in your typing, where a
  command for one folder had stopped after that folder
  (`test_search_prompts_script_ends_with_its_reader`; over ssh on a Linux
  host on 2026-11-19 a script that wrote so ended after the folder it was
  in, and one without the write ran to its end). The command has 60 s for
  each folder, the time the folders' commands had together; for that day
  the whole host had 60 s, which a host that has just started can pass,
  as it reads the transcripts from the disk (4.6 s for 0.78 GB on the
  devbox, 0.34 s later), and a search that runs out of time shows none of
  the host's matches. See the known gaps for what is left.
  With several hosts, each host's
  matches show as they come. A
  search shows every project unfolded, and a folder whose name matches
  also when it has no session, so that you can start one there (before
  2026-10-18 the list said "No sessions match"). With "only running" on, a
  search, typed or limited to a project, also lists the sessions that
  stopped, as you search for one you remember (before 2026-11-02 it found
  only running ones); in a search the earlier sessions of a project come by
  their last use, newest first, after the running ones, and a search that
  finds nothing says "No sessions match"
  (`test_a_search_finds_stopped_sessions_with_only_running_on`).
* Switching to a project, as with the title bar's project picker, gives
  the keys to its center pane; when that has no tab, the Claude tab in
  front of its terminal panel takes them instead
  (`focus_box_of_project_in_front`), as the keys you typed then went
  nowhere (found on the Mac mini on 2026-10-18). It does so only while the
  keys are in that empty center pane or nowhere, so keys that something
  else has stay there. When the picker opens a project group the window
  has without a project yet, it dismisses the connection prompt once the
  project opened or failed to (`recent_projects.rs`); before 2026-10-18 a
  "Starting proxy…" prompt stayed over the project you left, as after you
  closed a project with the picker's ×, until you pressed Cancel. The
  picker closes only the prompt its own open showed, as another open's
  prompt, for another host, may show by then (before 2026-10-18 it closed
  whatever prompt showed).
* Keyboard: Up and Down move; Home, Page Up and Cmd-Up go to the first row
  to stop on, past a machine's title unless it is folded; Left on a session goes to its project, Left on
  a project folds it, Right unfolds; Left on a project that is folded, or
  that can't fold while only running sessions show, folds its machine, and
  Right or Enter on a folded machine's title shows its projects again
  (since 2026-11-13); Enter opens a session or folds a
  project, as a click does. With "only running" on, which shows every
  project unfolded, a click or Enter on a project header while the search
  box is empty shows only that project, its stopped sessions too, as its
  search button does, and the next one on it shows every project again,
  also after "only running" went off (before 2026-11-02 the click did
  nothing then, `test_a_click_on_a_project_with_only_running_on_shows_its_sessions`); Escape in the list goes to the search box, and in the search box
  clears the text, then the project the search is limited to.
* Ctrl-Tab, while the keys are in a Claude tab (its terminal or its box,
  also while the box is hidden: the terminal's `input_area` context, which a
  plain terminal's own input box doesn't add), the sidebar or the switcher,
  opens the switcher (`session_switcher.rs`): the sessions you looked at in
  this window, newest first (`viewed_at`, set in `follow_viewed_session` and
  for the session in front when the switcher opens, as a closed sidebar
  doesn't draw; kept only while Zed runs), then the other running ones of
  connected hosts by their latest activity, at most 20. Like the list, it
  has only running sessions (since 2026-11-19), and a stopped one while its
  tab is still open in this window, as its preview, with its title dimmed
  as a stopped row's in a search. Until then every session you had looked
  at stayed, also the ones you had stopped since, with nothing to tell
  them apart: 7 of 20 rows in a test window on 2026-11-18, between the
  running ones, and letting go of Ctrl on one started it again. It starts on the
  session you looked at before the one in front (the first row when no
  session is in front); each Tab moves down and Ctrl-Shift-Tab up,
  and letting go of Ctrl opens the selected session the way a click on its
  row does, so a quick Ctrl-Tab goes back and forth between two sessions.
  Escape closes it. Elsewhere Ctrl-Tab stays Zed's tab switcher; the
  bindings are in the macOS and Linux keymaps
  (`test_session_switcher_opens_the_session_looked_at_before`).
* A notice on a row (such as "Runs in another terminal on <host>") shows for
  5 seconds, in place of the title on a one-line row and of the second line
  on a card. A notice longer than 36 characters also shows whole in a toast.
* The last prompt on a row comes from the messages you typed, including
  those you sent while Claude worked that it took into that turn (Claude
  Code 2.1.302 writes these only as a "queued_command" attachment from a
  human origin), and from Claude Code's "last-prompt" record only where the
  part read of a transcript has none: Claude Code writes that record right after each
  message, but a fork copies its original's after the fork's first message.
  That record's text is shortened as the prompts are (`one_line_title`), so
  a pasted image's upload path shows as its file name on the card there too
  (`reads_stats_from_the_end_of_a_transcript`).
  A background job keeps the name of its first conversation after `/clear`
  (such as the prompt it was started with), so the conversation it shows
  next isn't titled with it.
* The highlighted row and the remembered file follow the terminal tab you are
  typing in, also one dragged into the center, or else the terminal panel's
  active tab. A tab that shows no session, such as a plain shell or one where `/exit`
  opened Claude's list, leaves the highlight on the session you opened last.
* A folder added with Add Project is saved without `.` parts, which Zed's own
  folder prompt adds as `<folder>/./`.
* Each session remembers the file you last looked at while its tab was
  active, and opens it again when you come back to that tab, keeping the
  focus in the terminal, but only for a session you looked at in this
  window before (`viewed_here`, in `follow_viewed_session`): another window
  of the folder, or the last run, which brings back its own files, may have
  looked at another file (before 2026-10-18 the file opened by itself in
  the other window after a restart).

## The search window

A modal like Zed's file finder (`search_window.rs`, since 2026-11-22) that
finds projects by name, sessions by title, and sessions by what you and
Claude wrote in them. The user asked on 2026-11-22: "For most of the time,
when I search, I use the search bar. What I want is to search for some
projects, more detailed messages, etc. Is there any way to make it more
convenient?" The usage record of his two Macs from 2026-11-13 to 2026-11-22
had 49 searches in the sidebar's box:

* Every one began with a click on the box and ended with clicks: Enter and
  the arrow keys were never used, and after 20 of them he clicked the X.
* About a third were for a project in which he then clicked "+", while the list showed every session
  with the word in a message of his: 177 sessions for "tmp", 117 for "zed".
* Only messages he typed were searched, and he tried several words in a
  row for one session.
* A row found showed its title and one line, and he opened two or three
  sessions in a row to find the one he meant.

He agreed to a mock of the window that day. The sidebar's own search box
and what it does stay.

| What | How |
|---|---|
| Opening | `claude_sidebar::OpenSearch`: Cmd+Alt+Shift+O on macOS, Ctrl+Alt+Shift+K on Linux and Windows, with the keys anywhere in the window (the action is the workspace's, whose key context the window's root has, the sidebar included). The key is not Cmd+Alt+O, which the owner was first told (2026-11-22): that one is Zed's key for `projects::OpenRecent`, and a function that works keeps its key; on Linux and Windows Ctrl+Alt+Shift+O is Zed's for `projects::OpenRemote`. A click on the sidebar's search box opens the window too, while the box is empty and the list isn't limited to a project. The box's tooltip then says "Search Projects, Sessions and Messages" with the action's key: the key was shown nowhere (review, 2026-11-22). |
| Closing | The action again, Escape, a click outside, and a pick. The window's text never filters the sidebar's list, and nothing is left to clear (`test_the_search_window_starts_a_session_in_a_project_and_opens_a_session`). |
| No text | The projects, by last use (the newest session's), newest first, 8 at most (`RECENT_PROJECTS`). |
| Projects | The projects a search in the sidebar's box shows by name (`searchable_projects`, made by `rebuild_entries`: not a hidden one, nor one whose sessions are all hidden unless it is open in this window) whose name has the text. The name equal to the text first, then the names that start with it, then the others, each by last use; 5 at most. A row: the name, the machine and the folder ("devbox · /home/me/tmp", "this Mac · ~/temp"), and on the selected one "↵ new session". Enter or a click starts a Claude session there with `start_new_session`, which the project's "+" calls (`test_projects_come_first_by_how_their_names_match`). |
| Sessions | The sessions of those projects, the hidden ones left out unless they show, whose title as the row shows it (`shown_title`) has the text: the running ones first, then by last use; 8 at most. A row is one line: the title, the project with "running" or "stopped", then, once a machine found the text in a message of the session too, the line of that message, and the age as the list words it. The line comes beside the title, so that the row keeps its height and the rows under it their places. A long title starts 16 characters before its match, after "…", and the line 6 characters before its match: a title cut at half the panel's width with the match in the part cut off, beside a line cut before its match, showed no match at all (review, 2026-11-22). The line is yours ("You:"), or Claude's ("Claude:") when yours says what the title says, as a session's title is most often its first message ("wallaby care" beside "wallaby care"; `FoundLines::beside_title`). The project and the status give way to the line when the row is short of room. Enter or a click opens the session with `open_session`, as a click on its row does, a stopped one too. |
| In messages | The sessions not in the group above with the text in a message of yours (one you typed, or one you sent while Claude worked) or in a text of Claude's (not in a tool call, a tool's result, Claude's thinking or what Claude Code adds to a conversation), with their number at the right of the group's title. A row: the title, the project and the day of the last use, and under it up to two lines, "You:" and "Claude:", each the first line of the first such message that has the text, from its start when the match is within 40 characters of it and else from 40 characters before the match, 200 characters at most (`line_around_match`). The first 20 show, and a last row "Show all N" shows the rest: Enter on it puts the first of the rows that came at the list's top, highlighted (`test_sessions_by_title_then_by_message_each_once`, `test_a_line_is_cut_around_its_match`). |
| A session's place | The project's name, and the machine too when the sidebar lists projects of more than one ("alpha · devbox", "alpha · this Mac"): sessions of folders with the same name on two machines read the same before (review, 2026-11-22; `session_place`). |
| A row that shows never moves | The projects and the sessions found by their titles show with the key and keep their one line. The sessions found by their messages show once every machine has answered, or a second and a half after the last key (`MESSAGES_HELD_FOR`), newest first; until then the group's title says "searching…". What a machine brings later goes below the rows that show, newest first among themselves, under a line with the machine's name ("devbox · answered later", `Row::Later`, no row to stop on), and the number in the title and "Show all N" follow (`messages`, `later`, `messages_to_add`). The highlighted row stays on its session. Before, each machine's answer sorted all rows anew: in review on 2026-11-22, with 15 sessions on this machine and 15 on an SSH host that answered a second later, a click on the first row's place opened this machine's session 0.75 s after the typing and the host's after 1.7 s, and all of the user's 49 searches had ended with a click, on a Mac that answers before the devbox. For some hours the wait was one second and the later rows had no label: a host that answered 23 ms after it had all its sessions under this machine's, which read as older ones (second review, that day) (`test_sessions_a_machine_finds_later_go_below_the_ones_that_show`, `test_rows_of_the_search_window_stay_when_a_machine_answers_later`, which checks each row's place on the screen before and after; `rows_stay_under_the_pointer_when_the_host_answers_later` in `search_scenarios.py`, with half a second of delay on the loopback). |
| The panel's height | The rows have 480 px at most and scroll beyond that; the panel ends under its bottom row for one row and for a hundred. With the limit on the list itself the panel's background went on to the window's bottom once the rows didn't fit (review, 2026-11-22). While the sessions found by their messages are waited for, the rows' part is 240 px high at least (`WAITING_ROWS_HEIGHT`), and a click there does nothing: a click where the first row was to come, 0.6 s after the typing, was a click outside the panel, which closed the window, and what was typed next went into the message box behind it (second review). Up, Down, Home and End bring the highlighted row into view; the list knows a row's height only once it drew it, so the last row shows by the list's end (`test_the_search_window_ends_under_its_bottom_row_and_shows_the_highlighted_row`). |
| A long text | A text of more than 200 characters (`LONGEST_MESSAGE_QUERY`) is not searched for in the messages, as it goes to each host as an argument of a command; the group's title says "not searched: more than 200 characters". |
| Keys | Up and Down go through the rows of all groups, past the groups' titles and around the ends; Enter picks. The window's root has the key context `Picker`, so they are the file finder's keys. The first row of the first group is selected for each new text; rows that come later, as a host answers, leave the selection on its row. A row under a pointer that rests is not selected as the rows change under it: only a pointer that moved selects (`pointer`). |
| Nothing found | "No projects or sessions match", once no machine is searched any more. |

Where the matches come from:

* Projects and titles: from the sidebar's memory as it was when the window
  opened (`Catalog::of`, lower-case copies made once), on the same frame
  as the key. The text is the box's in lower case without what an input
  method hasn't confirmed, as for the sidebar's box (`search_text_of`).
* Messages: 300 ms after the typing stopped, for two characters or more,
  each machine searches its index of what you and Claude wrote in its
  transcripts (`claude_index`): Zed itself for this machine, where
  Claude's answers are in the transcripts alone, in the folders that hold
  the sessions' transcripts (`search_local_messages`), and on each
  connected SSH host of the window the host's `zed-term`, for the folders
  the sidebar's own search reads (`hosts_to_search`, `search_messages`,
  `zed-term search <text> <folder>...`). A host that has no `zed-term` of
  this Zed, as a Windows host or a kind of machine Zed carries none for,
  is searched by the script of before (`search_prompts_script`), which
  stays as it was; the sidebar's own search box goes the same two ways.
* Why an index. Reading the transcripts for each search is too slow where
  they are many. On the user's devbox the script took about a minute for
  any text (2026-11-22, over the four projects his sidebar lists there:
  1154 transcripts with their worktrees' folders, 8.8 GB, one project
  alone with 119 worktree folders and 5.7 GB: a word that is nowhere
  67.9 s, "zed" 56.1 s for 155 sessions, "tmp" 64.3 s, "rate limit"
  67.9 s, "x" 47.3 s, the same on a second and a third run). The time is
  the reading: that machine, with 30 GB of memory, many Claude sessions
  and 13 GB of transcripts in 1767 files, doesn't keep them in its file
  cache, so `cat` of the one project's 888 files takes 33 s every time,
  the disk's 170 MB a second, where one file greps at 1.6 GB a second once
  it is cached. The script of before 2026-11-22 has the same first step,
  so the sidebar's own search was that slow there too: nobody had measured
  it with his data (the 0.34 s in the code's comments was 0.78 GB on
  2026-11-19, and the test instances' transcripts are small and cached).
  On his Mac mini the script took 16 to 39 s over 1883 MB (macOS has BSD
  grep 2.6.0, which reads about 65 MB a second with `-i`). What a search
  needs is a small part of those bytes: over 187 transcripts of two of
  the devbox's folders (1642 MB) the text of your messages and of
  Claude's text blocks is 7.0 MB, 0.43 %.
* The index. Each transcript has an index file,
  `~/.cache/zed-claude/search/<the transcript's folder>/<session>.index`
  on the machine that holds the transcript, next to the sidebar's marks,
  for you alone as the transcripts are: the folders 700 and the files 600
  whatever the umask, also the ones that were there (for some hours of
  2026-11-22 they were as the umask made them, 775 and 664 on the devbox,
  with the text of your messages in them; third review). It starts with a
  line of fixed length (how many bytes of the transcript it covers, its
  own length, and marks of the transcript's first line, of the last 64
  bytes it covers and of its own texts), and then holds, in the transcript's order, each message of yours and each
  text of Claude's: whose it is, its length, the text. A message of yours
  is one you typed (`promptSource` typed or queued) or one you sent while
  Claude worked and Claude took into that turn, an attachment of the type
  `queued_command` in the mode `prompt` from a human (until the review of
  2026-11-22 these were passed by, 423 of them against 4300 typed ones in
  the devbox's last 600 transcripts; what a background task tells comes as
  such an attachment with other marks, and is none of yours); a text of
  Claude's is the text blocks of a reply, without tool calls, thinking and
  subagents' replies (`your_message`, `reply_text`). A transcript only
  grows at its end: a search first reads what is new in each transcript of
  the folders asked, from the byte its index covers on, whole lines only,
  so that a last line that is still being written is read once it is whole,
  and starts an index over when its transcript got shorter, has another
  first line or other bytes where the index last ended (a transcript
  replaced by one with the same first line and at least the old length
  kept its index for good before the last bytes were looked at: found by
  text that was gone, new text not found), and when the index's own texts
  are damaged, as by a wrong length in the file, which made the texts
  behind it unfindable for good (third review). A file in a transcripts' folder whose name is no
  session's id, hex digits and dashes, is no transcript and is not read
  (`is_session_id`). The index file of a
  transcript that is gone is removed, and so is the index of a folder of
  transcripts that is gone from `~/.claude/projects`, as a worktree's:
  only index files, only in folders right in the index's folder, and none
  while the transcripts' folder can't be listed
  (`remove_indexes_of_folders_gone`). One
  look for the marks of the two kinds of records passes by the lines of
  attachments and requests, which are nearly all of a transcript, and only
  the others are read as JSON. A line longer than 64 MB is passed by
  without being held in memory (a file of 300 MB without a line break took
  Zed from 735 to 1040 MB during each search, second review). Then the
  index files are searched, in any case of the letters: of each session
  the first message of yours that has the text and the first text of
  Claude's, each with the line that has it, of a very long line the 2000
  characters around the match. There is no limit of 64 KB to a record and
  none of three records of Claude's, which the script has. A text of more
  than 200 characters is searched for on no machine, from the window and
  from the sidebar's box (`LONGEST_QUERY`, in `search_messages`): one of
  100,000 characters kept a host's `zed-term` busy for half a minute.
  When an index file can't be opened, read or written, as in a folder
  that can't be written or on a full disk, the transcript's texts are
  read into memory for that search: the answer is the same, slower, the
  error is in Zed's log and on `zed-term`'s stderr once for a search, and
  the group's title in the window says "the search's index could not be
  written". Before, such a transcript was left out without a word: 0 of
  64 sessions found with an index that could only be read, 24 of 64 on a
  full disk (third review;
  `test_a_search_answers_without_an_index_it_cannot_write`,
  `test_the_index_is_for_its_owner_alone`,
  `test_a_transcript_replaced_with_the_same_first_line_starts_over`,
  `test_a_damaged_index_starts_over`,
  `test_the_index_of_a_folder_that_is_gone_goes`,
  `test_a_very_long_text_is_not_searched_for`,
  `test_the_search_box_asks_no_host_for_a_very_long_text`,
  `test_a_search_finds_the_text_of_messages`,
  `test_a_search_reads_only_what_is_new`,
  `test_the_index_follows_a_transcript_that_was_written_anew`,
  `test_a_very_long_line_is_passed_by`; the script and the index give the
  same answer for the same files otherwise,
  `test_the_search_of_this_machine_answers_as_the_script_does`).
* Reading ahead, and two at once. Twenty seconds after a window's sidebar
  started, and every twenty seconds for machines or folders that came
  since, the sidebar has each machine bring its index up to date, so that
  the first search doesn't wait for the transcripts to be read
  (`ClaudeSidebar::read_ahead_for_search`, once for a machine's folders in
  a run of Zed, for all windows): this machine on two of the background
  executor's threads, a host with `zed-term index --idle <folder>...`,
  which sets itself the lowest priority for the processor (nice 19) and,
  on Linux, the idle class for the disk, by system calls of its own, as a
  host may have no `ionice` program; that class is kept to by the kernel's
  BFQ scheduler alone, and with another one the call changes nothing. A
  search and the reading ahead take the transcripts one by one, and each
  locks the index file of the one it reads, without waiting
  (`File::try_lock`): the one that finds a file held leaves the reading
  to its holder, so that no transcript is read twice, and a search takes
  what that index file has as far as its first line says, which is
  written last; the next search finds the rest. For some hours a search
  waited for the lock, and behind a reader that was stopped, as one at
  the lowest priority on a busy host can be, it didn't answer in 8 s,
  with one `zed-term` on the host for each key (third review;
  `test_a_search_does_not_wait_for_an_index_another_one_holds`,
  `test_two_searches_at_once_read_each_transcript_once`). A search that
  the next key replaced ends at each thread's next line, with what it read
  in the index (`test_a_search_given_up_stops_reading`); on a host,
  `zed-term search` writes an empty line after each transcript, and ends
  once nobody reads.
* What it costs on the user's devbox, with the four projects his sidebar
  lists there (2026-11-22, `zed-term` for Linux aarch64): the first build
  with `--idle` read 1154 transcripts of 9304 MB in 43.2 s and left an
  index of 11.9 MB (16 MB on the disk, 1154 files); again, with nothing
  new, 0.09 s; a search, with the look for what is new, 0.073 to 0.078 s:
  "rate limit" (1 session), a word that is nowhere, "zed" (155 sessions,
  54 by a message of his, 138 by a text of Claude's), "tmp" (109),
  "侧边栏" (62), "x" (497), "house" (11). The script took 47 to 68 s for
  each of these. For one folder the index and the script named the same
  sessions for "zed" (64), "侧边栏" (48) and "rate limit" (1); over the
  four folders "x" found 497 sessions where the script had found 498 an
  hour earlier, with sessions running in between. The two differ in what
  they count in three places, each way: the script counts a record of
  yours longer than 64 KB as soon as its pattern matched in it, without
  reading the message, and reads a last line that has no line break yet,
  where the index reads the message's text and whole lines; and the index
  reads every text of Claude's, where the script looks at three records.
  Which of these, or a transcript that went in that hour, made the one
  session was not looked up.
* What it costs, on the build instance on 2026-11-22 (NVMe disk), over
  transcripts made in the shape of the devbox's (1154 transcripts,
  8410 MB, one project with 900 of them in 120 worktree folders, four of
  300 to 600 MB; a test session's records with lines of 49 and 72 KB
  repeated), with the file cache dropped before each cold run: the first
  build with 8 threads 12.4 s, with `--idle` on 2 threads 16.4 s, which is
  the disk's speed there; the index 12.1 MB, 15 MB on the disk in 1154
  files; nothing new 0.08 s, cold 0.34 s; ten transcripts grown by a
  megabyte each 0.09 s, cold 0.42 s; a search, with the look for what is
  new, 0.09 s, cold 0.42 s, for a word that is nowhere as for one in a
  thousand sessions. `zed-term` grew from 882 KB to 1293 KB for Linux
  aarch64 and from 999 KB to 1551 KB for x86_64, as it reads JSON now;
  it is still one static program without C code. Before the index, for
  some hours of 2026-11-22, Zed read every transcript of this machine for
  each search (0.06 to 0.19 s on the Mac mini once its 2.3 GB were in the
  file cache, 0.85 s for the first search after a start); the index takes
  that reading away too, and one way serves this machine and the hosts.
* While a machine hasn't answered, the group's title says "searching…";
  when the matches show is in the table above. Each machine's search is a
  task of the window: the next key drops them, which ends a host's command
  (the script's write before each folder, see [The list](#the-list)) and
  this machine's reading at each thread's next line
  (`test_a_cancelled_search_stops_reading`), and an answer for another
  text than the window's shows nothing
  (`test_the_search_window_finds_sessions_by_their_messages`).
* What the script of a host without `zed-term` does: for each folder one
  `grep` for the transcripts that have the text at all and, for each of
  those, one `grep` that keeps the records of yours and Claude's, one for
  the records that have the text inside the string of a `"content"`, a
  `"text"` or a `"prompt"` (the pattern follows a JSON string past its
  escaped quotes, `message_pattern`) and one `awk` that hands over the
  first such record of yours and the first three of Claude's that hold a
  text block (`REPLIES_READ`). Zed reads each as the index does and counts
  it when the message's text has the search text: a record that has it in
  a tool call written into the same record is no match
  (`test_a_record_that_matches_in_a_tool_call_alone_is_no_match`). A
  record comes back cut at 64 KB: one of yours that is longer counts
  without a line, one of Claude's doesn't count. The text goes to the
  script as a transcript writes it (`as_json_writes`): a text with a
  quote, a backslash or a tab in it, as `"hi"` or `c:\users`, found no
  transcript before 2026-11-22.
* What the script costs, measured on a test instance on 2026-11-22 with
  the script text taken from the source, over 15 folders with 300
  transcripts of 161 MB (a real transcript of Claude Code 2.1.330 copied
  with its records repeated 1 to 8 times, as for the numbers of
  2026-11-19), the best of five runs, for the script before, the script
  as the sidebar's box runs it, and as the window runs it: a word in a
  message of every transcript 0.58 s, 0.33 s and 0.34 s (300 records back
  for the box, 898 for the window); a word in 15 transcripts 0.11 s,
  0.10 s and 0.10 s; a word that is in every record as a part of the
  folder's path and in no message 0.53 s, 0.35 s and 0.34 s (300 sessions
  found before, none now); a word nowhere 0.05 s each. A first version
  gave the pattern the whole transcript: 14 s and 28 s for the word in
  every transcript, as the pattern is slow on the lines of 50 to 75 KB
  that attachments and requests are; the `grep` for the kinds of records
  in front of it took that away. These are times of the script alone on
  the host; the 0.3 s wait and the connection come on top.

Where it differs from the mock of 2026-11-22: a match is shown as Zed
shows one in its pickers, in the accent color, where the mock had a yellow
background; the groups' titles and the bottom line ("↑ ↓ move", "↵ open",
"esc close") are plain text without key caps; a project on an SSH host
shows its folder's whole path, as the sidebar doesn't know the host's home
folder; a session's age is the list's ("2h", "3d"); a session found by
its title and by a message shows once, with the message's line beside its
title, where the mock's second picture had it in both groups.

## The message box

Every tab the sidebar opens for a session (also previews and tabs reopened
after a restart) gets a message box below the terminal (`ClaudeInput` in
`input_box.rs`). Over SSH every key typed into Claude makes a round trip to
the host before it shows; the box shows it at once and sends the message in
one paste. The box is the Agent Panel's message editor
(`MessageEditor::new_with_edit_predictions`): mentions of files and symbols
as creases, pasted images, the slash command menu, Copilot.

While the box hides Claude's input row, an input method's composition typed
into the terminal, as with Pinyin right after a click on the terminal, shows
at the start of the last row in view, right above the box, and its
candidate window opens there (`ime_bounds` in
`crates/terminal_view/src/terminal_element.rs`,
`a_composition_shows_above_rows_a_view_hides`); once committed, the text
goes to the box as typed text does. Before 2026-10-23 the first composition
was drawn on the hidden row and didn't show (found in the review of
2026-10-19).

When the box can't read Claude's input row and a message comes back, it
logs at warn level what it read: "claude tab … box can't read Claude's input
row", the session's Claude Code version, the terminal's size, the rows the
box hides, what `read_screen` made of the screen and the screen's rows as a
test's `rows(...)` (`log_unread_screen`, `screen_report`). The command
`claude_sidebar: copy claude screen` (`CopyClaudeScreen`) copies the same to
the clipboard at any time, for a screen the box misreads, so the rows go
into a test as they are (`the_screen_copies_as_a_test`).

The text decides what is sent. Claude Code reads `@path`, `@"path with
spaces"` and `@path#L5-6` when a message arrives (checked with 2.1.301);
its own `[Image #1]` attachments load after the paste and would miss the
Enter that follows, so images become paths too.

### Claude's input row

The box reads the bottom 24 rows of the screen (`read_screen`): a rule, rows
starting with `❯` (`!` in shell mode), a rule, then a footer of up to five
rows with a word Claude puts there (`⏵⏵`, `⏸`, `for shortcuts`, `for
agents`, ...). That is **Prompt**. The footer can hold a plugin's note
("⚠ bedrock-tools: …") and a status line of the user's own under the mode.
A list Claude waits on, such as the folder trust check, AskUserQuestion or
Claude's model picker (a row of key hints such as "Enter to confirm · Esc
to cancel", or an option with the mark, "❯ 1. …"), is
**Question**; anything else, such as Claude starting, is **Other**. Only the
rows after the last rule of the screen count for Question, or the whole
screen when it has none (`shows_question`): Claude's lists put their hint
there (AskUserQuestion, the folder trust check, which the fullscreen
renderer draws at the top of a tall screen) or draw no rule (/model,
/status, /help have a border of `▔`), while the conversation, which can
quote the hint's words or hold a message starting "1. ", is above it, as in
the transcript view of Ctrl+O, which has no input row (checked with
2.1.309 and both renderers, `the_words_of_a_reply_are_no_question`,
`claudes_lists_of_2_1_309_are_questions`; before 2026-10-23 a hint's words
anywhere on the screen counted, and the transcript view of a reply that
mentioned "Esc to cancel" read as a question, which moved the keys into the
terminal).

The hint is known by its shape (`is_list_hint`): Claude separates its parts
with "·", and one of them starts with "Esc to " or "Enter to ". The words
after the key change with the version of Claude Code and with the panel:
/help said "Esc to cancel" in 2.1.322 and says "←/→ to switch · Esc to
close" in 2.1.327, as /resume and /permissions do, /config says "Esc to go
back", and /model "Enter to save · Esc to cancel". Before 2026-11-19 only
the words "Esc to cancel", "Enter to confirm" and "Enter to select" counted,
anywhere in a row, so /help, /resume, /permissions and /config of 2.1.327,
the version in use since 2026-11-18, read as Other: the box said "Claude
shows something above", and in a background session the keys reached the
panel only once the host could be asked for the session's size, up to 5 s
later. A sentence that names the keys starts no part with them and is no
hint: "Press Enter to show it here" under a tab that watches, or a reply's
"Press Esc to cancel".

Claude folds a hint wider than the tab at its words, of which "·" is one,
so the part that tells can start a row with its "·" ("· Esc to close") or
go over two rows ("… · Esc" and "to close", "… · Esc to" and "close").
The rows that follow each other with no empty row between are therefore
also read as one (`is_question`). Until that rule, on 2026-11-19, each row
was read alone and the parts were split at " · ", which found none of the
three shapes: /resume of 2.1.327 read as Other in tabs of 30 to 32, 37 to
39, 47 to 50, 65 and 66 columns (the panels drawn at every width from 30
to 85 columns and 40 rows in a terminal outside Zed, without an API;
/permissions was read at every width), and so did /resume of 2.1.322 at 70
columns, which had been a question until the parts were split earlier that
day (found in the review of that fix). /config in a tab narrower than 46
columns is still Other, see known gap 53.

For a session with a name, Claude Code closes AskUserQuestion and a
permission question with the rule that carries the name, under the hint
(2.1.322 and 2.1.327; the input row has the name in the rule above it).
A rule in the last row of the screen that isn't empty therefore ends the
question and is not the rule to look after (`shows_question`). Before
2026-11-19 it was: no row came after the last rule, and every question of a
session with a name read as Other. On the test instance on 2026-11-18
(`question.py`) the keys reached an AskUserQuestion 3.6 to 4.7 s after it
showed, against 0.3 s in a session whose name was still its job's; 2 of 6
permission questions kept the keys in the box for more than 3 s, where a
"1" went into the box; and a message sent meanwhile came back after 10 s
with "Claude doesn't show its input row" in place of waiting for the
answer. A session gets its name with its first prompts, so this was nearly
every question. The transcript view ends with its own hint under its rule,
also in a session with a name, and stays Other.

The rows each rule of `read_screen` was made from. A new version of Claude
Code can draw any of them another way; `claude_sidebar: copy claude screen`
gives the rows for a new test, and running the new version in a terminal
outside Zed against the test harness's stand-in for the API (in tmux, 70
columns and 40 rows, as on 2026-11-19) shows its questions and panels
without a real session.

| Rule | Made from | Tests |
| --- | --- | --- |
| The input row: a rule, `❯` rows, a rule, a footer with one of Claude's words (`read_prompt`, `FOOTER_MARKERS`) | 2.1.301 in 57 columns on the devbox, with a tip, a queued message and a status line; 2.1.309 in 120 columns, both renderers | `finds_claude_input_row`, `reads_a_footer_with_a_status_line_and_plugin_rows`, `the_words_of_a_reply_are_no_question` |
| The session's name in the rule above the input row (`is_upper_rule`) | a version not written down, also cut to "name ─" in about 10 columns; 2.1.327 in 70 columns | `a_very_narrow_input_row_is_read`, `questions_of_a_session_with_a_name_end_with_its_rule` |
| A question by its marked option or its hint after the last rule, or on a screen without a rule (`shows_question`, `is_question`) | AskUserQuestion of 2.1.301; AskUserQuestion, the folder trust check, /model, /status and /help of 2.1.309 in 120 columns and 40 rows, both renderers; /model of 2.1.323 | `questions_and_lists_hide_the_input_row`, `claudes_lists_of_2_1_309_are_questions` |
| The hint by its shape (`is_list_hint`) | /help, /resume, /permissions, /config and /model of 2.1.322 and 2.1.327 in 70 columns, 2026-11-19 | `panels_of_2_1_327_are_questions` |
| The hint folded over rows (`is_question`) | /resume, /permissions and /config of 2.1.327 at every width from 30 to 85 columns, /resume of 2.1.322 in 70 columns, 2026-11-19 | `a_hint_folded_in_a_narrow_tab_is_a_question` |
| The rule with the name that closes a question | AskUserQuestion of 2.1.322 in 66 columns (the tester's capture of 2026-11-18) and of 2.1.327 in 70 columns; the permission question of 2.1.327 | `questions_of_a_session_with_a_name_end_with_its_rule` |
| The transcript view is no question | 2.1.309 in 120 columns; 2.1.322 and 2.1.327 in 70 columns, in a session with a name | `the_words_of_a_reply_are_no_question`, `questions_of_a_session_with_a_name_end_with_its_rule` |
| Claude's list of sessions (`is_session_list`) | the list after /exit and after the session ended in about 30 columns (version not written down), and in 12 columns (2.1.302) | `a_narrow_list_of_sessions_is_known` |
| Work, by the spinner row or "esc to interrupt" | 2.1.309, both renderers | `only_claudes_own_spinner_row_tells_work` |
| A footer cut before "esc to interrupt" doesn't tell that Claude is idle (`footer_row_is_whole`) | 2.1.322 at 30, 44, 50, 52, 54, 56, 60, 66, 68, 70, 76 and 90 columns, idle and through a turn (`footer_probe.py`, 2026-11-19) | `a_cut_footer_does_not_tell_that_claude_is_idle` |
| A turn that is over while its agents run in the background, by the conversation's last line (`is_agents_wait_row`) | 2.1.309 in 120 columns; the words for agents and workflows read in the program of 2.1.328; no screen of a tab narrower than the footer was captured | `waiting_for_a_background_agent_reads_as_idle` |

Claude's
list of background sessions (`claude agents`, as after /exit in a
background session's tab, told by its input row's placeholder and its
footer, `is_session_list`) is Other too, although it has an input row, as
its text would start a new session. Claude's list of sessions is known by
Claude's own input box: its footer under the last rule (the rows a narrow
tab folds it into joined) starting "enter to" or "That session " ("ended",
"was stopped"), or containing "enter to open ·" or "back to the list", or
its input row between the last two rules holding the placeholder
(starting "❯ describe a task", folded over three rows at 12 columns).
Words above the input box, as in a reply that quotes the list, don't count
(before 2026-10-18 the placeholder and "enter to open ·" first counted
anywhere on the screen, and then the last 6 and 3 non-empty rows counted,
so a reply ending with the quoted placeholder read as the list)
(`a_narrow_list_of_sessions_is_known`, also with the 30-column screens
after /exit and after the session ended, and a 12-column one). While the
list shows, the bottom row says "Claude lists its sessions" (what you
type there starts a new session), with Use it (Ctrl+G)
(`claudes_list_of_sessions_says_what_typing_there_does`). The note
follows the list also when the screen before it read the same, as
"Resume this session with…" after a stop elsewhere
(`the_list_of_sessions_after_a_stop_elsewhere_says_so`). The box never
moves the keys into that list (`move_focus_to_terminal` refuses to), also
when the list came while the box waited for the host. When the box gave
the keys to what showed in the terminal and the list of sessions comes
after it, as after `claude stop` elsewhere (first "Resume this session
with: claude --resume …", then the list), the keys come back to the box
(`the_keys_come_back_when_claudes_list_of_sessions_shows`).
Prompt
also tells the mode from any footer row ("⏵⏵ bypass permissions on") and
work, from "esc to interrupt" in the footer, also when a narrow tab cuts it
to "e…", or from a spinner row such as "✽ Sautéing…", "✻ Flowing… (12s)"
or "✻ Compacting conversation… (2s)" (up to four words ending in "…", the
glyph at the start of the row, where Claude draws it with both renderers,
as a reply's rows are indented and one can quote such a row:
`only_claudes_own_spinner_row_tells_work`; before 2026-10-23 an indented
one counted) anywhere above the input row (plugins can draw a box between
the two). "✻ Waiting for 1 background agent to finish" is no spinner row,
as it doesn't end in "…": while a background agent runs, Claude 2.1.309
takes a message at once as a new turn and Escape does nothing, so the box
treats it as idle (Send, nothing held back), while the session's registry
says busy, which the sidebar's row shows
(`waiting_for_a_background_agent_reads_as_idle`). The box reads that row
too, as the conversation's last line (`is_agents_wait_row`,
`Screen::Prompt::waits_for_agents`, since 2026-11-19): a glyph, "Waiting
for" and a number, also folded over rows by a narrow tab, and with
workflows ("… 2 background agents and 1 dynamic workflow to finish", the
words of Claude Code 2.1.328). The row stays in the conversation when a
later turn goes on under it, so one with anything of the conversation
after it doesn't count. With it the turn is over whatever the host says,
which a cut footer needs (below). A footer without "esc
to interrupt" tells that Claude is idle only when its row with the mode
shows all Claude put in it (`footer_row_is_whole`,
`Screen::Prompt::footer_whole`, since 2026-11-19). Claude gives what
comes after the mode the columns the mode leaves, cut with "…", and none
when none are left: with "⏵⏵ bypass permissions on (shift+tab to cycle)"
a tab of 54 columns shows "· e…" while Claude works, one of 52 columns
only "·", and one of 50 or fewer the mode alone, folded at a word with
its first row showing, the same rows while Claude is idle (Claude Code
2.1.322 at the widths in the table above, `footer_probe.py` on a test
instance on 2026-11-19; 51 and 53 columns were not tried). And Claude
Code draws no spinner row while a reply's text comes in. So in a tab of
52 columns or fewer the screen shows nothing of Claude's work for as
long as a reply's text streams. The box took every
input row without a spinner row or the hint for an idle Claude: in the
test instance's tabs of 52 columns it read Claude as idle 0.2 s into a
turn of 2.2 s and again with each reply's text, 4 times in the middle of
a turn (`sendwait.py`: 5 sends of "Do 4 steps. Then say only W", on an
SSH host and on this machine, 10 changes of the reading for each send
before and 2 after; in a tab of 133 columns 2 before and after). A row
that ends in "·" or "…" is not whole, nor one that has no " · " and no
room for " · e…" and the two columns Claude leaves empty at the tab's
edge. With such a footer and no spinner row the session's status on the
host decides (`ClaudeInput::working`), as on a screen that isn't
Claude's input row, once it changed since the screen started to show
work (`status_at_work`), unless the conversation ends with the row of
a turn that waits for its background agents: the host says busy until
the last of them ended, and for some hours on 2026-11-19 such a tab had
Stop for its button, held a message with a file or a command back until
the agents ended, and sent every Escape of the empty box to Claude
(found by reading the code; the footer "⏵⏵ bypass permissions on
(shift+tab to cycle) · ↓ to manage" of such a turn has 61 columns, and
more with a count of agents or a pull request's number). In the first
moment of a turn the host still
has the idle status from before (the working one came 0.2 to 0.6 s after
the spinner row over SSH on the test instance, where the stand-in for
the API streams text 0.1 s after the message), so a status that hasn't
changed since the screen started to show work doesn't count. The status
is taken as a spinner row or the hint first shows after a screen without
either. For some hours on 2026-11-19 it was taken again with every
screen that showed work, so the status of a turn's end that came before
the screen's last spinner row counted as the one from before the work,
and Claude read as working until the next turn, with Stop for the
button and `zed claude send --wait` running into its limit (found by
reading the code; it needs the terminal's bytes to come later than the
host's status, which was 0.1 s behind the screen on the test instance,
and was not seen). In such a tab the
end of a turn shows when the host tells it, about 0.1 s later on the
test instance; in a tab with room the screen tells at once, as before
(`a_cut_footer_does_not_tell_that_claude_is_idle`,
`a_cut_footer_leaves_it_to_the_host_whether_claude_works`). The reading
decides when a waiting message with a file or a command goes, whether a
message sent at once presses Escape first, whether the box's Escape
stops Claude, the button (Stop or Send), the Compact button and `zed
claude send --wait`. The
rule above the input row can carry the session's name ("──── name ─", in
a narrow tab only "name ─"), and a folded long paste has the footer "paste
again to expand", in place of the mode for a few seconds (the box keeps the
mode it read before). The rows between the rules can be more than the box
hides, as for a long message Claude put back after a stop; the terminal
then shows them. Of a text taller than its input row allows, Claude shows
the rows around the cursor, without the first row and its `❯`, and says in
the rule how many are above ("─── ↑ 102 more ───"): a row under such a
rule is Claude's input row too (since 2026-11-21, `read_prompt`). Read as
another screen until then, it made the box say "Claude shows something
above" and give the keys to the terminal ("Typing in the terminal") for
the 1.5 to 5 s a message of 120 lines took to arrive over a slow
connection (netem, 150 ms and 200 kbit/s, or 400 ms), as a message goes
in pastes that stand in Claude's input row in full while they arrive
(`a_tall_input_row_that_shows_its_end_is_read`). Under the footer, after an empty row, Claude can list the
agents and workflows that run in the background; those rows (up to 8) hide
with the input row and show again right above the box, one row each in the
terminal's font (`TerminalView::set_rows_above_input`). The terminal keeps
its size for them: the rows they take go out of view at its top, so the
conversation moves up by those rows. Prompt also gives a plugin's note from the footer (`plugin_note`, without its "⚠") and what waits in Claude's input row
(`input`), one row per line, and nothing for Claude's hint in an empty
input row ("Press up to edit queued messages"), which the box tells by how
Claude draws it: dim, but for the cell under the cursor (`read_rows`,
`Terminal::screen_row_dim_cells`, since 2026-11-21). Until then it knew
three sentences (`is_input_placeholder`, kept for a screen read without
its attributes), and Claude Code 2.1.330 has more, as "Message @<name>…"
while you look at an agent or teammate and "Taking your message back…"
(the review of 2026-11-21, from its binary), which read as text left there
(`a_dim_hint_in_claudes_input_row_is_no_text`). Claude's input row hides as soon as it shows;
its going away counts once it lasts 0.3 s, as Claude clears and draws again
in steps.

The box keeps the height it has with one line of text in the layout and
grows over the terminal from there, so the terminal's size, and Claude's
screen, stay as they are while you write (a size change makes Claude draw
everything again). What shows above the text grows over the terminal the
same way: the thumbnails and the messages that wait (see "Messages that
wait"). The box measures all of it as one and keeps it out of that height
(`measured_height`, `rest_height`), so whatever comes to stand there later
is left out too. Before 2026-11-18 only the thumbnails were, and the rows
of the waiting messages, added on 2026-11-06, counted into the height in
the layout: the terminal lost a row or more while a message waited and got
them back when it went, and Claude drew its whole screen again both times.
In six days of the usage record 23 of 967 sends waited long enough for
such a row: 15 with an image or a file, whose row shows while "Uploading…"
does, and 8 that waited for Claude
(`waiting_messages_leave_the_terminal_size_alone`). The
box draws once more after a frame in which its height, its lines or what
is above its text measured differently, as the rows the terminal moves up
follow from that. While Claude's input row shows, the box covers it and
the rows above it, so a waiting message's row covers the row of Claude's
spinner. While Claude asks something, or shows anything else,
or you use Claude's own input after Ctrl+G, the bottom of the terminal must
stay in view, as it holds the answers or Claude's input row: the terminal's
rows then move up by as many rows as the box grows over them with its
lines, its thumbnails and the messages that wait
(`rows_to_raise`, `TerminalView::set_raised_rows`), its top rows going out
of view, and empty rows at its bottom go under the box first; once Claude's
input row is back they are where they were. Before 2026-11-14 the box kept
the height of one line then and scrolled, so a message of several lines
showed only its last line while Claude asked
(`a_box_of_several_lines_keeps_them_while_claude_asks`).
When Claude's input row first shows in a tab, also one that was a preview
or took the size of the tab in front, the terminal gets two rows more than
the input row takes (`SPARE_ROWS`): one for the row of notes above the input
row, and one for a footer row that comes later (a plugin's note such as the
language coach's after each message). After that it grows only when the
input row takes more rows than it has, by two more when the list of
background tasks grew (it grows a row at a time), and not at all for the
second after a send, while the message the box pasted shows in Claude's
input row. Claude 2.1.302's fullscreen renderer keeps two rows above its
input row: one for its spinner ("✻ Proofing…", empty while it is idle) and
one for notes at the right end ("Ctrl+Y to paste deleted text", "◉ xhigh ·
/effort", "Image in clipboard · ctrl+v to paste"), and draws a short
conversation at the top of the screen. The box hides the input row with its
footer, and the row of notes whether a note shows or not; the rows it hides
are the most the empty input row with its footer took since the tab got its
width, plus the row of notes (`most_rows`), and the empty rows under the
footer. While the input row with its footer and the empty rows above it
take fewer, as when a footer row went while Claude works, only those are
hidden, so Claude's spinner, which comes a row lower then, stays right
above the box. A short conversation, which Claude draws at the top under
its banner, would move up a row each time instead, so when the banner is in
the top 4 rows (`is_short_conversation`), told by its title (`banner_title`) or by its picture, as
when a plugin's note covers the title in a narrow tab, the hidden rows stay
that most, and the spinner's lowest row goes under the box
(`a_short_conversation_stays_when_a_footer_row_goes`, with the title; the
picture alone: no test). Before 2026-10-18 only the title counted, and with
the note over it the conversation moved a row for the note's 4 seconds.
Rows the terminal gets come empty under Claude's screen in the alternate screen until Claude draws for
the new size, so they are hidden too for that moment (a preview that became
a Claude tab showed Claude's rule and notes above the box for a frame). So
neither the spinner nor a note moves a conversation by a row, and a footer row that comes and goes
moves a short conversation once, the first time (2026-10-17: hiding the
empty rows above the input row too moved a short conversation by three rows
each time the spinner came or went, and four spare rows put three rows of
its top out of view). While rows are hidden, the terminal keeps its
rows on its bottom edge (`TerminalElement`), so the hidden ones start on a
row's edge and none shows in part above the box; a row the terminal's top
edge cuts in part is covered with the terminal's background, and the
terminal's cursor isn't drawn in a hidden row, where its edge could show a
device pixel above the box (the preview's cursor waits in its hidden input
row). A click anywhere in the box, also around its text,
puts the keys there, and every click in the box, also on its text, which
the editor keeps for itself, checks the session's size
(`capture_any_mouse_down`; see the row about another terminal of another
size below).
Notes ("Waiting for Claude…", "Claude is asking
above") take the place of the model's name in the middle of the box's
bottom row, so they don't change its height (see "The bottom row").

A preview's box sends what you type to the preview script and offers no
commands, mode or model, as the preview's own input row is not Claude's.
The box finds the preview's input row by the hint under it, by its first
words "Claude starts when", which a narrow tab keeps together when it
folds the hint (`preview_input_rows`); the input row with its rule and the hint may take up to 16 rows (twice `MAX_HIDDEN_ROWS`), as a very narrow tab folds the hint into many rows. Once it sent your message, the rows it hid stay hidden until Claude draws,
although the script took the hint it found them by away (the preview's
input row with the message showed above the box for a moment before).
The preview's script finds where the conversation ends by counting its
rows at the terminal's width. A line with wide characters, as in Chinese,
is counted the way the terminal wraps it, a character that doesn't fit at
the end of a row going to the next (`conversation_rows`; before 2026-10-18
width divided by columns, and the rule drew over the conversation in a
narrow tab) (`the_conversation_rows_are_counted_as_the_terminal_wraps_them`).
The script counts widths in a UTF-8 locale of its own, as the terminal of
an app started from the Dock may have none, where Chinese counted by
bytes (`conversation_rows`).
After clearing the screen it waits until the
terminal's size stays for 0.1 s (at most 2 s) before it draws, as the tab
gets its message box right after the script starts; the box gives a
preview tab the rows the preview's input row, its rules and its hint take
as soon as it is attached (`preview::input_rows`, which folds the hint the
way the script does), so the tab gets its final size in the same frame as
the box, and the script draws once. While the new shell shows its prompt
and the typed command, the tab is covered (`TerminalView::cover_content`,
set by the sidebar for a preview tab); the box uncovers it 50 ms after the
preview's input row shows at the tab's size with the box
(`uncover_once_drawn`), and the cover goes by itself after 3 seconds.
Only a preview's tab is covered. The cover is a child of the terminal's
container, painted before the terminal's scrollbar and before the box,
whose rows above its first grow up over the terminal. For some hours on
2026-11-19 the tab of a Claude session on this machine, whose attach
script was typed into a new shell then, was covered too, until its
screen showed more than the shell taking the typed command, and the
cover was painted after everything else in the window (GPUI's
`deferred`), to hide the scrollbar of a terminal without a size. Such a
tab runs the script as its program since the same day and has no shell's
rows to hide (see "Background, no linked tab, local" in the click
table), so that cover and what told the box the typed command are gone,
and the cover is painted in its place again: painted last, it lay over
the upper rows of a draft of several lines in a preview's box, and over
anything else drawn in the terminal's place, as the command palette,
until the preview had drawn (found by reading the code on 2026-11-19,
not seen in a window; the painting order has no unit test).
Before 2026-10-18 every preview opened with the init command and its
marker in view for 100 to 200 ms, then changed size three times (46, 42,
47 rows), and the preview's input row and hint showed above the box while
the conversation jumped (found on Linux, r49)
(`a_preview_gets_its_size_at_once_and_shows_once_drawn`,
`the_input_rows_are_counted_as_the_script_folds_its_hint`). Before
2026-10-18 the script also asked the terminal for the cursor position,
and its resize handler read the answer from the input, which took a
message the box sent during a resize, as when a restored draft with an
image made the terminal a row taller as Enter cleared it. The box keeps its one-line height also for a draft that comes
back with images (it measures what shows above its text, `measured_height`).
The script titles the tab `claude` once it read a message, "claude preview: sent" right before it hands the message to Claude (before `claude --bg … -- message` runs, or before `exec claude --resume … -- message`), "claude preview: attach" before `claude attach` on the path that opens an old background job, which takes no message, and "claude preview: not started" when Claude didn't start. On the attach path the box sends the message again once Claude's input row shows (`PREVIEW_ATTACH_TITLE`; the note under the input row still works too). Claude's own title doesn't tell whether the message arrived: when Claude's input row shows and neither "claude preview: sent" nor "claude preview: attach" was seen, whether Claude got the message isn't known, so it comes back into the box with "Claude started, but whether it got your message isn't known: it is back in the box." (`the_previews_message_goes_again_when_its_script_opens_an_old_session`, `a_message_whose_handoff_wasnt_seen_comes_back_into_the_box`). A message that comes back from that path is no longer kept as one to send again too, so the draft has it once (`a_message_that_comes_back_from_an_old_session_is_in_the_draft_once`). On the `claude --bg` path the script sets "claude preview: sent" before `claude --bg` runs (measured on 2026-10-19: `claude --bg` registers the job within 0.1 s and returns within 0.35 s, so a quit loses the message only in those 0.1 s), so a quit or a closed tab in the seconds it runs doesn't keep the message as the draft; when it fails, the title turns "claude preview: not started" and the message comes back into the box (`the_script_titles_its_tab_before_each_handoff`, `a_message_comes_back_when_the_previews_claude_doesnt_start`). The
preview counts as having read its message once its tab's title is
`claude` or differs from the title at send time (Claude, which the script
starts, gives its own title soon after), looked at every 100 ms. A message
whose title didn't change within 3 s (`PREVIEW_READ_TIMEOUT`) comes back
into the box with "The preview didn't get the message. It is back in the
box.", and the next one goes to the preview again
(`a_message_the_preview_didnt_read_comes_back`,
`a_message_the_preview_read_stays_read_once_claude_retitles_the_tab`).
A message goes to the preview only once its script waits for one, which
its own input box at the bottom of the screen shows: the last `❯` row, the
rule under it and its hint down to the bottom, read joined, as a narrow
tab folds the hint over several rows (`preview_waits_for_message`;
`preview_input_row`, used by `preview_shows_hint` and
`preview_input_rows`); words of the conversation above that quote the
hint don't count (before 2026-10-18 the hint's words anywhere in the
bottom rows counted, so a conversation quoting them let a message go
before the script read input, and at about 20 columns, where the hint
folds as "Claude starts / when you send a / message", the first message
always came back) (`the_previews_input_box_is_known_by_its_rows`), as
before that the terminal sends no bracketed
paste and the script's input would take the message's first line for all
of it; one typed ahead into a new preview tab waits in the box until then
(`a_message_typed_ahead_into_a_preview_waits_for_its_script`). The 3 s
count from when the preview's hint shows; one the script never got to
read comes back after 90 s. Until the preview's script gave the message
to a Claude it started, in the background or in the tab, which it tells
by titling the tab "claude preview: sent" right before
(`PREVIEW_SENT_TITLE`; its `claude` title only tells the script read it,
and it may still be looking for an old background job), or, when the
preview opens an old background session,
until the box sent it again once Claude's input row showed, the message
is part of the session's draft, and counts as text the box holds, so
closing the tab writes it back also after another window's box saved
over the draft (`undelivered_preview_message`). Once Claude has it, a
quit or a closed tab doesn't bring it back, which would send it twice
(`preview_read`); before 2026-10-18 the `claude` title counted, so a quit
or a closed tab while the script still looked for a background job lost
the message (`the_previews_message_is_the_draft_until_claude_started_with_it`).
When Claude then doesn't start (`claude --bg` failed), the script prints
why, titles the tab "claude preview: not started" and waits for a message
again; the box, which watches the title until Claude's input row shows
(at most 90 s), puts the message back with "Claude didn't start, see the
tab. Your message is back in the box.", and the next Enter tries again
(before 2026-10-18 the script ended and the message was lost)
(`a_message_comes_back_when_the_previews_claude_doesnt_start`). A message
sent while the preview still had the one before comes back with it, after
it, when Claude didn't start
(`a_message_waiting_for_the_preview_comes_back_after_the_first`). When
the Claude the preview started ends before its input row shows, as at the
trust question of a folder, the tab is a shell again: the message comes
back, the bottom row says "Claude ended" with Reopen, and the box sends
nothing more there (`shell_in_front` once the preview's script ran).
The automatic resend after "your message goes once it shows" sends the
text the preview got, without the box (`send_message`), so what you typed
meanwhile stays there with its images and files. If another message is
already on its way, the preview's message goes into the box after what
you typed, and you send it yourself
(`the_previews_message_goes_again_without_what_you_typed_since`). The box
looks for the note "your message goes once it shows" only under the
preview's input row, where the script prints it, as the conversation
above can have those words
(`a_conversation_quoting_the_previews_note_sends_the_message_once`). The
resent message counts as a draft change until it went, so a quit
meanwhile saves it
(`the_previews_message_waiting_to_go_again_is_kept_as_the_draft`). A
message sent to the preview gets no Escape and Enter for Claude's command
menu, as zsh's input takes them as Alt+Enter, a new line
(`a_command_sent_to_the_preview_gets_no_menu_keys`).
Once Claude's input row shows in the tab, the box is a Claude box: it fetches
the commands and hides the input row (`a_preview_becomes_a_claude_tab_once_claude_runs`).

| Event | What happens | Test |
|---|---|---|
| Claude's input row shows | The terminal gets as many rows beyond what shows as the input row has (at most 8, plus up to 8 rows of the background list under the footer), and those rows are out of view with the row of notes above them, so the conversation and Claude's spinner end right above the box, or above Claude's list of background tasks, which shows right above the box. The terminal keeps the most rows it got, so a footer row that comes and goes (a plugin's note) doesn't resize it. | `finds_claude_input_row`, `a_long_input_row_is_counted_whole`, `reads_a_footer_with_a_status_line_and_plugin_rows`, `reads_a_plugins_note`, `reads_what_waits_in_claudes_input_row`, `the_box_sends_and_hides_claudes_input_row`, `the_background_list_hides_with_the_input_row`, `a_plugin_note_after_the_first_message_keeps_the_terminal_size`, `claudes_spinner_and_notes_leave_the_conversation_in_place`, `claudes_notes_above_the_input_row_stay_out_of_view`, `clipped_rows_leave_the_terminal_size_alone` (terminal_view) |
| You click into the terminal, or drag over its text to select it, while what you type there would go into the box (the row below: Claude's input row, or a preview's, is hidden under the box, and you didn't move the keys to the terminal with Ctrl+G) | The keys stay in the box, or come to it when they were elsewhere, and the input row stays hidden; the drag selects, and a Cmd-click on a path or a link opens it, as with the keys in the terminal (`InputArea::on_click`, asked by the terminal's mouse handler; `TerminalView::pressed_without_keys` lets the terminal follow the pointer until the button is up). Whose selection it is depends on Claude Code: with its fullscreen rendering it takes the mouse, selects in its own view and copies on release, which it does with the keys in the box too (Claude Code 2.1.332, end to end on 2026-11-26); without it, in a preview, or with Shift held, the terminal selects, and Copy (Cmd+C) in the box with nothing selected in the box copies what the terminal has selected (`copy_terminal_selection`); with a selection in the box it copies that. With nothing selected in the box or the terminal, Copy in the box copies nothing and leaves the clipboard, as in Claude's own input row: the editor would copy the box's line, so the Cmd+C the owner pressed after a drag in Claude's view replaced what Claude had just copied with the draft, or with an empty line, and the paste gave that ("为什么copy不灵", 2026-11-26, some hours after the keys began to stay in the box; before, the keys were in the terminal after the drag, where Copy with nothing selected does nothing). The usage record gets `click-terminal`, `copy-terminal-selection` and `copy-nothing-selected`. Before 2026-11-26 the click moved the keys to the terminal: on the Mac mini from 2026-11-19 to 2026-11-26 the owner clicked into a Claude tab's terminal 123 times and clicked back into the box after 109 of them (29 s later in the median), on the MacBook Pro 103 and 96 times in two days, while typing there, which brings the keys back too, did so 1 and 3 times; the owner had it changed ("改"). At a question, a panel or any other screen of Claude's, and after Ctrl+G, a click gives the terminal the keys as before; Ctrl+G is the way to Claude's own input row from the box. | `a_click_on_the_terminal_leaves_the_keys_in_the_box`, `a_click_on_the_terminal_leaves_the_keys_with_an_area_that_keeps_them` (terminal_view), `clipped_rows_leave_the_terminal_size_alone` (terminal_view); end to end `a_click_on_the_terminal_leaves_the_keys_in_the_box` in `box_keys_scenarios.py` |
| You type or paste text into the terminal while the input row it goes to is hidden under the box: Claude's, or a preview's while it waits for its message (not after Ctrl+G, nor after text the box didn't take went into the terminal, as an answer typed on a question, until the terminal loses the keys: Claude's own input row shows then and takes what you type) | The text goes into the box at its cursor, as typed there, and the keys go back to the box, so what you type shows there and Claude's input row stays hidden (`InputArea::on_text`, `type_from_terminal`; before 2026-10-18 the input row showed, also for an Escape, Backspace or arrow key typed in the terminal). Other keys, such as Escape, Backspace, the arrows and Enter, go to Claude and leave the input row hidden. On a question, a panel or any other screen, all keys go to the terminal, except in the 1.5 s after it took the keys without an act of yours at it, when text still goes into the box and an Enter in the first 0.5 s goes nowhere (see "Claude shows a question"). While the box itself is hidden (`terminal::ToggleInputBox`), what you type goes to the terminal and its hidden rows show, as before. The box reads the screen this moment (`takes_terminal_text`), so a question that came in the last 300 ms, before the box settled on it, gets the keys (before, on 2026-10-18 for a while, they went into the box). So a stopped message that came back selected is replaced by what you type. While a message waits for an image pasted right before Enter, the text waits for the next message, as keys typed in the box do (`held_keys`; before, it was lost). Text the box doesn't take, and pasted images and files, go to the terminal and show its hidden rows, as before 2026-10-18; only keys such as Escape, Backspace and the arrows leave them hidden. Not once the shell is in front again, as after Claude was killed in a local tab, whose last screen stays (`shell_in_front`). Held text keeps the line breaks and tabs of a paste. Ctrl+V typed into the terminal, with which Claude reads an image from the clipboard, shows the hidden rows too. | `text_typed_into_the_terminal_goes_into_the_box`, `text_typed_into_a_previews_terminal_goes_into_the_box`, `a_question_that_just_came_gets_what_you_type_in_the_terminal`, `text_typed_into_the_terminal_while_a_message_waits_for_its_image_is_held`, `clipped_rows_leave_the_terminal_size_alone` (terminal_view) |
| You type or paste text into a pi tab's terminal | It goes to pi, as before: pi's own input line, hidden while empty, shows with the text and goes again once it is sent or cleared ([pi sessions](#pi-sessions)). The box can't take it, as pi can't tell Zed in time whether its input line or a picker has the keys. | `pi_scenarios.py` (`pi_remote`: no input line under an empty box) |
| Ctrl+G from the box into the terminal | The input row shows, so you can use Claude's own input (such as to edit a queued message), and what you type goes there, until the terminal loses the focus. | `clipped_rows_leave_the_terminal_size_alone` (terminal_view), `text_typed_into_the_terminal_goes_into_the_box` |
| The box gets more lines | It grows over the terminal; the terminal keeps its size. While Claude asks something, the terminal's rows move up instead of going under the box (see "Claude's input row"). The box's lines aren't the terminal's, so the part of the terminal row its top edge cuts is covered with the terminal's background (the cover is drawn from the box's top edge; drawn from its bottom it hid the box's own bottom border). An image of a message Enter already took shows no thumbnail, which would grow the box for a moment. The thumbnails and the messages that wait, above the text, grow the box the same way. | `a_taller_box_leaves_the_terminal_size_alone`, `waiting_messages_leave_the_terminal_size_alone` |
| Claude ends in a local tab, as after /exit or `claude stop`, and the tab shows its shell | Since 2026-11-19 only in a tab whose command was typed into a shell, as a preview's whose Claude ended: the tab of a Claude session runs the attach script as its program and has no shell (`shell_in_front` is false for a tab with a task, `a_tab_whose_program_is_the_script_has_no_shell`), so it ends as an SSH tab does: it closes when the script ends without an error, and otherwise the box says "Terminal ended", with Reopen (see "The tab's task ended"). All the terminal's rows show; the focus stays where it is (it moved to the shell before) and the box says "Claude ended", with Reopen, and sends nothing (the shell would run it). Only after Claude's input row showed in this tab (`prompt_shown`): a tab that attaches shows its shell for a moment first. A message that waited and would go into the shell (Claude never started in the tab, or ended while the message waited) comes back into the box, whose bottom row says "Claude isn't running in this tab. Your message is back in the box." The local tab's shell has the terminal when the terminal's foreground process is the shell (`shell_in_front`, with `Terminal::shell_pid`, see the link rules for local sessions), whatever the screen still shows, such as Claude's last screen after it was killed; the guards that keep a message from going check only that, and the tab counts as back at its shell when that holds and the screen isn't Claude's input row (`back_at_shell`). All the rows show again only once a program other than the shell was in front of the tab, as the script the sidebar types (since 2026-11-19, see "A preview or a session tab (local or SSH) that opens behind another tab"). Before 2026-10-18 that never held on a Mac, so the box didn't say "Claude ended", took the shell for a screen of Claude's, moved the keys into the shell, and didn't stop a message from running there as a shell command. | No test |
| Claude shows a question, or anything else, after its input row showed once | The bottom of the terminal shows in full. When the screen is Claude's list of sessions (`is_session_list`), the keys don't move into it and nothing more happens, as what you type in that list starts a new session, such as after `claude stop` sent the tab back to it. Nor do they move to a screen with nothing on it, which Claude shows for a moment between two of its views, as before the list after /exit, or to anything that shows between a command that leaves for the list (/exit, /quit, /background: `leaves_for_session_list`) and the list itself; such a command also never counts as one whose screen you asked for (`answers_command`). After /exit in a tab of 30 columns the screen was empty for 0.16 s on a test instance and then showed the list; in the full run of 2026-11-21 the empty screen once stayed the 0.3 s a screen needs to count, was taken for what the command leads to, a rule of that day made for panels the box can't read, and got the keys until the list was known and the box took them back (`narrow_exit_then_message` in `run.py`). An unreadable first frame of the list that comes without such a command, as after `claude stop` elsewhere, can still take the keys of an empty, idle box when it stays 0.3 s: the box takes them back once the list is known, and what you type in the 1.5 s after such a move goes into the box (see below). If the box had the focus in the active window, was empty and you hadn't typed for 1 s, the focus moves to the terminal ("Answering in the terminal", with a Back button). When the box held text, a message of the box waited or was on its way, or you had typed in the last second, the keys stay in the box (`may_move_focus`), and nothing moves them later but you: with Ctrl+G or the Answer button, or, in the empty box with no message waiting, with an arrow or Enter (`hand_keys_to_question`, since 2026-11-21). Up or Down gives the question the keys and goes on to it, where it moves the cursor, which answers nothing; Enter gives it the keys and goes no further, so the Enter that hands over never confirms an answer; the bottom row then says "Answering in the terminal". Letters and digits always go into the box: a character you type never answers a question you didn't turn to. Only a screen the box settled on as a question hands over so; at a panel it can't read the arrows go through the box's messages as before. While a message of the box waits behind the question, an arrow or Enter in the empty box hands nothing over and the bottom row tells how to answer: "Your message goes after Claude's question: Ctrl+G to answer it" (since 2026-11-21; until then they did nothing there, and at the folder trust check Down said "Claude doesn't run in this tab yet"; the second review of that day). Until 2026-11-21 the keys stayed in the box for as long as the question showed, Down did nothing, Up went through the messages you sent, and the Enter of the empty box went to Claude and confirmed the answer under the question's cursor (see "Enter in an empty box"): in the sweep of that day with Claude Code 2.1.330, a draft in the box as a permission question came, deleted then, and Down and Enter, meant for "2.", confirmed "1. Yes", so the command ran; the same with the question to leave plan mode. The first fix, for a few hours that day, let the question take the keys by itself once the box was empty and a second had passed since your last key, and a review found what that does: with the draft deleted and 1.4 s of thought, the "2" of "2 things to fix" picked "2. Yes, and always allow access to …", the command ran and the allow rule stayed; a message sent behind the question left the box empty, the question took the keys while the bottom row still said "Answer Ctrl-G", and the "1" that started the next message picked "1. Yes"; and after a click elsewhere and back the question never got the keys. No rule hands the keys over on a timer any more. In the moment after the keys went to what Claude shows without an act of yours at it, as it took them by itself or an arrow or Enter in the empty box handed them over, you may not have read it, as with a dialog that opens under your hands; so what you type then is still taken as meant for the box (`handed_at`, since 2026-11-21). For 1.5 s (`QUESTION_GUARD`) text typed or pasted into the terminal goes into the box and brings the keys back with it, and the question stays as it is; for the first 0.5 s (`ENTER_GUARD`) an Enter goes nowhere and the bottom row says "Claude asks above: Enter again answers it"; arrows go on to the question, as they answer nothing. Once a Down went to the question since the keys moved, from the empty box or typed at the question, the Enter after it goes at once (`down_went`): Down has no use in an empty box at a question, so you are picking in it, and the owner answers so, Down and Enter quickly after reading (with the half second for every Enter, Down and Enter 0.2 s apart left the Enter unsent; the third review of 2026-11-21). The half second stays for an Enter with no Down before it, as the second of two Enters, and after Up: Up is the box's key for the last message, pressed with Enter to send that again, and at a question its cursor wraps to the last answer, "4. No" of a permission question and "Yes, I trust this folder" of the folder trust check (Claude Code 2.1.330, in a terminal outside Zed), which Up and Enter pressed for the last message would confirm. Text keeps its 1.5 s whatever arrows went. After that, or once the keys got there by an act of yours at the question (Ctrl+G, the Answer button, a click on the terminal, a click on the session's row, a command or key of yours that opened what shows, Claude's list for going back), every key is the question's, digits too, as in Claude Code. A tab that comes to the front another way than by a click on its session's row (or Enter on that row in the sidebar), as with the tab switch keys, a click on the tab's title, the switcher of Ctrl+Tab or its project coming forward, gives its question the keys with that moment of guard, as a window coming forward does: the sidebar tells the box of the row's click (`ClaudeInput::note_row_click`, `row_clicked_at`), and nothing else counts as you turning to the question. Until the third review of 2026-11-21 any tab that got the keys counted: after Ctrl+PageUp from another session's box to a tab behind in which Claude asked, the "2" of a message begun 0.3 s later picked "2. Yes, and always allow access to …" and the command ran. The terminal view asks the box before a key typed into it goes to Claude (`InputArea::before_key`, in `key_down` and for the keys the keymap sends as `terminal::SendKeystroke`, which Enter, Escape, Up and Down are), and the box takes the text through `InputArea::on_text`, as it does at Claude's input row. Until that day the keys were the question's from the moment it took them (the second review, Claude Code 2.1.330): a message begun 0.5 s or 1 s after a permission question showed, with the box empty and idle before, lost its "2" to "2. Yes, and always allow access to …", the command ran and the box held "things to fix"; two Enters 120 ms apart in the empty box, the first handing the keys over, confirmed "1. Yes", and "No, exit" at the folder trust check; and Up in the empty box, pressed for the last message, handed the keys over, after which the "1" of "1 more thing" picked "1. Yes". What a command sent from the box leads to within 3 s of Claude taking it (`COMMAND_ANSWER`, `command_taken_at`), as the picker of /model or /effort, takes the keys without that pause, as you sent the command to answer it, when the command went at your Enter (`command_at_enter`: within a second of it; a command that waited in the box until Claude was done goes seconds later, and what it leads to comes by itself, settles and takes the keys as a question that comes does, with the guard: until the third review of 2026-11-21 it counted as opened by you from when Claude took the command, and with /memory sent while Claude worked, whose panel came 6 s later, a sentence begun 0.4 s after the panel showed vanished into the panel) (since 2026-11-13; before, such a picker came within the second after your Enter, the keys stayed in the box, and Up and Down went through the box's history until you clicked the terminal; `a_commands_picker_takes_the_keys_at_once`, `model_picker_takes_the_keys` in `box_scenarios.py`). A window in the back can show a screen of another terminal's size, which reads as something else, so its box keeps the focus, and the box neither asks the host nor claims the size there (`screen_left_prompt` returns at once: asking the host then held off the claim when the window came forward); a question that came while you weren't in its tab, the window in the back or the keys elsewhere in the window, as with the tab behind another (`left_prompt_unseen`, noted when Claude's input row goes), takes the keys once the tab has them in the active window, as it would have when it came: when the window becomes active, or when the box gets the focus, as on a switch to the tab or a click on its row (`give_keys_to_unseen_question`); a question you left for the box before keeps the keys in the box, and so does one you went to the terminal for yourself, when you come back to the box with Ctrl+G. A question that had the keys when you left its tab, as for another session's row, has them again when the tab's box gets the keys from outside the tab, as on a click on its row: that click is you turning to the question, and the arrows and Enter you press next answer it (`keys_left_in_terminal`, noted as the terminal loses the keys to anything but this tab's box, `give_keys_back_to_question`, since 2026-11-21). Until that day the keys came back to the box, whose Enter went to Claude and confirmed the first answer, while the arrows did nothing; once that Enter only handed the keys over, the Enter after a click on the row answered nothing (`a_session_that_asks_stays_in_its_project` in `nav_scenarios.py` failed twice in two runs on the merged branch). Before 2026-11-18 only the window counted (`inactive_since`): in a tab you switched to, the keys stayed in the box, where Up and Down go through the messages you sent and a digit is text, until Ctrl+G or a click on Answer; of 7 clicks on a row that asked in six days of the usage record, 3 were followed by an Enter in the empty box 1.4 to 2.1 s later. A question counts as having come when the tab first reads it, also with no input row of Claude's before it (`question_first_read` in `apply_screen`, since 2026-11-19): Claude asked while the tab watched the session shown on another Mac and the tab took it back, or before the tab attached to the session, or while the tab's `ssh` was away. Before, the question's coming hung on Claude's input row going, which the tab never saw in these three, so the keys stayed in the box as before 2026-11-18, and nothing looked again (found in the review of that fix; moving between Macs with one session is the first case). A question comes once: one the tab read before, with no input row of Claude's since (`question_came`), is to the tab the same question when it reads it again, after its `ssh` started again or after the session came back from another Mac, and the keys stay where they are, so a question you left for the box stays left (from 2026-11-19 until this rule it took the keys again about a second after the Mac woke, and a digit typed then picked an answer; found in the review of that day's second round). The tab can't tell a new question from the one it read when Claude's input row never showed in it in between, as when you answered the first on another Mac and Claude asked again there: that one keeps the keys in the box here, which says "Claude is asking above". A question in a tab where Claude never ran is the folder trust check and never takes the keys by itself, see the next row. A switch to a tab also gives it its size as it shows, before Claude drew for it, so the box notes the terminal's size when it looks at such a screen and waits a second from then (`note_terminal_size`, as `claim_session_size` does since 2026-10-18): asked at once, the host told the size before, and the box gave the session a row less and back, which Claude drew two more times. The panel or picker a command sent from the box leads to, within 3 s of Claude taking it (`answers_command`), shows without the 0.3 s the box otherwise gives a screen to settle (since 2026-11-19): until then the box still hid the panel's last rows, with its hint, for those 0.3 s and then moved the panel up by as many (on the test instance on 2026-11-18 /help was whole 640 ms after Enter, 290 ms after it came; `a_commands_panel_shows_whole_at_once`). For a background session the box first asks the host the session's size (`ClaudeInput::session_size`), also while it holds text, and waits at most 1.5 s for the answer; it doesn't ask within 5 s of its last question to the host or of the box's start, and then only a screen read as a question takes the keys at once, while another screen, which can be another terminal's, is looked at again once the host may be asked. While the box gives the session this terminal's size (the row less and a second after), Claude draws for the new size and what shows isn't a question yet, so the box looks again a second later and moves the focus if the screen still isn't Claude's input row (on the Mac mini on 2026-10-18 the focus went to the terminal for that moment and the first keys typed after switching windows went into Claude's own input row). When the host's size differs from this terminal's, the screen is another terminal's, larger than this one, which the box can't read. The box then gives the session this terminal's size, if you are in the tab and someone used this machine after the screen changed (see the row about another terminal of another size; without that the focus stays in the box), and an empty box moves the focus when it next reads a screen other than Claude's input row, which is then Claude's question drawn for this size (`focus_after_claim`; that screen uses the mark up whichever rule gives it the keys: on 2026-11-19 a question the tab reads first took them by its own rule and left the mark, and the next screen that wasn't Claude's input row, as the note of a tab that watches, moved the keys out of a box you had gone back to; found in the review of that day's fixes, `the_mark_of_a_claimed_size_is_used_once`); a box with text claims the size and keeps the focus (before 2026-10-18 a box with text never asked the host, and kept showing the other terminal's larger screen). When the sizes are the same, or the host can't tell (Windows) or doesn't answer in time, an empty box moves the focus if the screen still isn't Claude's input row then. Otherwise the focus stays and the box says "Claude is asking above" in the warning color, with an Answer button that does what Ctrl+G does (panels such as /help end with a list's hint and count as lists; anything else: "Claude shows something above", with a "Use it" button, unless the terminal shows nothing at all: a tab that attaches to a running session counts as one where Claude ran, and said so for the 0.1 to 0.3 s before `claude attach` drew, with every tab opened for a running session, until 2026-11-19; `an_empty_terminal_shows_nothing_to_use`). The whole sentence of each note, such as "Ctrl+G to answer, Escape to close it", shows on hover. Escape in the box goes to Claude, which closes a panel or cancels a question, also with text in the box, which stays (see "Escape in the box"). The panel a command sent from the box leads to takes the keys at once also when the box can't read it as one (`answers_command`, since 2026-11-21): /status of Claude Code 2.1.330 in a tab of about 50 columns is taller than the screen, its hint out of view, so it reads as something else, which never counts as Claude having taken the command (`shows_command_taken`); it came within the second after the Enter, and the keys stayed in the box ("Claude shows something above"), where the arrows don't reach it (the sweep of that day). So what shows within 3 s of a command Claude isn't known to have taken counts as what the command leads to, in `may_move_focus` and, for a background session, before the host may be asked for the session's size (`screen_left_prompt`). In a tab of 52 columns on a test instance the same /status, sent while Claude worked, has the keys 2 s after the Enter ("Typing in the terminal"), and Escape closes it. A first change that day only let a command known as taken skip the wait for the host, which this panel never is: it had no test, and the review's probe showed the keys still in the box. /context, /copy, /compact, /clear and /recap sent at an idle Claude move no keys (the same instance): the screens that pass there, Claude's menu and a cleared screen, don't stay the 0.3 s a screen needs to count. | `questions_and_lists_hide_the_input_row`, `a_question_takes_the_focus_while_the_box_is_idle`, `an_arrow_or_enter_in_the_empty_box_hands_the_keys_to_the_question`, `what_you_type_as_a_question_takes_the_keys_goes_into_the_box`, `a_tab_you_switch_to_with_the_keys_guards_its_question`, `the_frames_after_exit_never_get_the_keys`, `what_a_command_that_waited_leads_to_is_guarded`, `enter_right_after_a_down_answers_the_question`, `the_enter_after_the_one_that_hands_the_keys_over_confirms_nothing`, `two_quick_enters_at_the_trust_check_confirm_nothing`, `an_arrow_that_hands_the_keys_over_leaves_what_you_type_next_to_the_box`, `a_question_you_turned_to_gets_what_you_type_at_once`, `a_question_never_takes_the_keys_from_the_box_later` (until the review of 2026-11-21 `a_question_takes_the_keys_once_the_box_is_empty_and_you_paused`, which asserted that the question has the keys a second later), `a_message_waiting_behind_a_question_keeps_the_keys_in_the_box`, `a_question_leaves_the_keys_in_a_box_whose_message_waits`, `the_box_tells_how_to_answer_while_a_message_waits_behind_a_question`, `a_question_you_left_for_the_box_stays_left_once_the_box_is_empty`, `a_commands_panel_the_box_cant_read_takes_the_keys_at_once`; `the_draft_deleted_leaves_the_keys_in_the_box`, `enter_in_the_empty_box_hands_over_and_confirms_nothing`, `a_message_behind_a_question_keeps_the_keys_in_the_box`, `two_quick_enters_in_the_empty_box_confirm_nothing`, `two_quick_enters_at_the_trust_check_leave_it`, `up_then_a_digit_leaves_the_question_alone`, `a_message_begun_as_a_question_comes_goes_into_the_box`, `a_tab_switched_to_with_the_keys_guards_its_question`, `a_panel_of_a_command_that_waited_is_guarded` and `down_and_enter_quickly_answer_the_question` in `box_asks_scenarios.py` (e2e, Claude Code 2.1.330), `a_question_that_came_in_a_tab_behind_takes_the_keys_when_you_switch_to_it`, `a_question_that_had_the_keys_has_them_again_when_you_come_back`, `a_question_that_came_in_a_window_in_the_back_takes_the_keys_when_it_comes_forward`, `a_question_the_tab_reads_first_takes_the_keys`, `a_question_a_new_tab_attaches_to_takes_the_keys`, `a_question_read_again_leaves_the_keys_where_they_are`, `the_mark_of_a_claimed_size_is_used_once`, `the_wait_after_a_new_size_counts_from_when_the_box_sees_it`, `a_commands_panel_shows_whole_at_once` |
| Claude asks something before its input row ever showed in a tab that starts Claude, such as the folder trust check of a new folder (a tab that attaches to a session that already runs counts as one whose input row showed) | The check never takes the keys by itself, also when the box is empty: its default answer, "No, exit", ends Claude, and the keys you go on typing for the new tab would answer it. The box says "Claude asks before it starts", with Answer (Ctrl+G). In the empty box with no message waiting, an arrow or Enter hands the keys over as at any question (`hand_keys_to_question`, since 2026-11-21): Down moves the check's cursor to "Yes, I trust this folder", and the Enter that hands over confirms nothing. Messages typed ahead wait in the order sent and go once the check is answered. From the box neither Escape (it would exit Claude) nor Enter reaches the check. Until 2026-11-21 the Enter of the empty box went to Claude: in the sweep of that day, in a new folder with Claude Code 2.1.330, Down did nothing and Enter confirmed "No, exit" ("Claude Code didn't start because this folder isn't trusted", the tab's task ended with exit code 1). The first fix, for a few hours that day, let the check take the keys as other questions did then, a second after the box was empty: with one message typed ahead and gone from the box, the Enter of the second, 2.5 s later, picked "No, exit", Claude never started and the box said "Couldn't send the message: the terminal ended" (the review of that day). | `the_trust_check_at_start_never_takes_the_keys_by_itself` (named `the_trust_check_at_start_keeps_the_focus_and_holds_messages` until 2026-11-21, then for a few hours `the_trust_check_at_start_takes_the_keys_and_holds_messages`, which asserted that the check has the keys), `enter_in_the_empty_box_hands_the_keys_to_the_trust_check`, `a_tab_that_starts_claude_says_so_until_its_input_row_shows`; `the_trust_check_keeps_messages_typed_ahead` and `the_trust_check_answered_from_the_empty_box` in `box_asks_scenarios.py` (e2e) |
| The tab's script starts a session that didn't run, as a stopped one on an SSH host, and Claude's input row hasn't shown yet | The bottom row says "Starting Claude…", with "Claude Code is starting this session, which didn't run. It shows here once it has started; a message you send waits until then." on hover, from when the script says that it starts Claude until Claude's input row first shows (since 2026-11-19). The attach script of such a tab starts Claude before anything of it shows, which takes as long as Claude Code takes to start: the tab and its box were there, the row's spinner had stopped as the tab came, and the terminal stayed empty for 0.6 to 10 s (7 opens of stopped SSH sessions on the MacBook up to 2026-11-15) with nothing telling that Claude was on its way. On a test instance with Claude Code 2.1.322 the terminal is empty for 0.2 s and then shows, for 0.2 s, what `claude attach` draws until the session answers (the transcript and "Session is starting — showing its transcript until it appears"); the note stays over that too. The script tells it, as only the script knows which way it goes: once it found that the session doesn't run, and before it starts it (`claude --bg --resume`, `claude attach` of a stopped job, or `claude --resume` in the tab), it titles the tab `claude (starting)` (`starts_claude` in `attach.sh`, `Set-Title` in `attach.ps1`, `remote::STARTING_TITLE`, which counts as the script's title wherever `claude` does, `is_attach_title`), and the box says so from that title on, also after the script's next title, until the first input row (`ClaudeInput::starting`). The script finds out 0.15 s or more after it started (`claude agents` on the devbox), and until then the box says nothing, as in a tab that attaches. For some hours on 2026-11-19 the sidebar's own list decided at the click (`store.live`), and was wrong both ways: a host not read yet, as every host but the front project's after Zed starts, has no list, though its rows show as running from what was remembered, so every first click on a session there said "Starting Claude…", with "which didn't run" on hover, for the 0.1 to 0.3 s the script took to attach; and a list kept while a project is disconnected, as over the devbox's daily reboot, still had sessions that had ended, whose tabs started Claude with nothing said (found by reading the code). A message you send meanwhile waits and says so after a second ("Waiting for Claude…"); a question Claude asks first, as the folder trust check, has its own note; a tab whose terminal ended, as when the script couldn't start Claude, says "Terminal ended"; a tab of this machine whose script ended is a shell again and says nothing. A tab from last time starts nothing and doesn't say it, nor does the tab of a new session, a fork or a pi session, nor a preview, which starts Claude with your first message. A tab that starts its session again says it by the same rule, which was not tried in a window: one whose connection dropped while the session went down with its host (`open <id> again`), and one that comes back in the project taking its project's place (`open <id> back`). Between the click and the box, while a project opens or connects, only the row's spinner tells. | `a_tab_that_starts_claude_says_so_until_its_input_row_shows`, `a_box_made_while_the_script_starts_claude_says_so`, `a_local_tab_keeps_its_rows_until_its_script_ran`, `tests::attach_script::says_by_its_title_that_it_starts_a_session`, `test_attach_titles`; `cases.py stopped` on a test instance, before the script told it |
| The input row shows again | The focus comes back to the box if it moved there by itself, or you moved it there with Ctrl+G to answer a question, and it is still in the terminal. A preview's own input row and hint (`preview.rs`) are hidden under the box the same way. | Checked end to end |
| Ctrl+G | Moves the focus between the box and the terminal (`terminal::ToggleInputFocus`). | `an_input_area_takes_drops_and_the_focus` (terminal_view) |
| The screen is not one the box knows | Nothing is hidden; a message waits at most 10 s for the input row (`READY_TIMEOUT`; 90 s while Claude starts, `STARTUP_TIMEOUT`, as Claude drops what it gets then), and when the input row hasn't shown by then and no question shows, the message doesn't go: it comes back into the box, whose bottom row says "Couldn't send the message: Claude doesn't show its input row" (before 2026-10-18 it went anyway, and a /help panel taller than a narrow tab, which hides the panel's hint, took it and lost it). The 10 s limit (`READY_TIMEOUT`) counts from when Claude's input row first shows in this tab (`prompt_shown`), also in a tab that attaches to a running session, whose `claude attach` can take long on a cold host; before that the startup limit applies (before 2026-10-18 such a tab used 10 s from the start, and an early message came back, and a first message that waited more than 10 s for Claude to start came back the moment Claude was ready) (`a_tab_attaching_to_a_running_session_waits_for_claude_to_draw`). A message that comes back gives the keys back to the box only when the box moved them to the terminal and they didn't come back to the box since: any focus of the box, by Ctrl+G, a click or the box itself, ends that (`a_message_that_comes_back_leaves_the_keys_where_you_put_them`). A message never goes into a question; the hint under a list ("Enter to confirm", "Esc to cancel") counts anywhere on the screen, as the fullscreen renderer draws the folder trust check at the top. Nor into Claude's list of sessions: a message that waits while the tab shows it doesn't go and comes back into the box, whose bottom row says "Couldn't send the message: Claude shows its list of sessions in this tab" (before 2026-10-18 it went into the list's input row, after 10 s or at once, and started a new session). While nothing is hidden, the empty rows at the bottom are the ones out of view, so a list at the top or a short conversation shows from its first row. | `read_screen` tests, `the_trust_check_at_start_never_takes_the_keys_by_itself`, `a_first_message_waits_for_claude_to_start`, `nothing_goes_into_claudes_list_of_sessions` |
| The background session is also open in another terminal of another size, such as one you started yourself (Zed's own tabs take the session from each other since 2026-10-23, so another Mac's tab watches rather than shows it, unless that Zed is older) | Claude Code draws a background session at the size of the terminal that attached to it or changed its size last, and sends that picture to every terminal attached to it. In the other terminal the screen is then smaller (rows empty under the footer, Claude's input row too high for the box to hide) or larger (cut or wrapped), and the input row shows above the box. Seen on 2026-10-17 with this tab at 57x93 on the Mac mini and the same session at 47x69 on the MacBook Pro. When you come back to a tab (`claim_size_for_you`: the box gets the focus, its window turns active, you click anywhere in the box, also on its text (`capture_any_mouse_down`), as after you used the session on another Mac, or you type a key in the box) and the session's own terminal on the host has another size (`stty` of its pty, `ClaudeInput::session_size`), or while you are in the tab and the screen stays a second smaller than the terminal, the terminal gets a row less for 0.4 s (`claude attach` reports a size only when it changed), so `claude attach` here gives the session this terminal's size again; the other terminal does the same once you use it there. Only a machine someone used in the last minute claims the size (`recent_projects::disconnected_overlay::user_is_present`, the idle time of the keyboard, mouse and trackpad on macOS; always elsewhere and in tests), so a Mac left with the session in its active window doesn't take the size back while you work on another Mac. A claim for a screen smaller than the terminal (`smaller_since`), whatever asked for it, and the claim the box makes for a question while the host says another size (see the row about questions) happen only when someone used this machine after the screen changed (`used_since`, from `recent_projects::disconnected_overlay::seconds_since_input`; always where the system can't tell, in tests, and for an idle time that is no valid duration, `Duration::try_from_secs_f64`), so after you move to another Mac, the Mac you left doesn't take the size back during the minute it still counts as used. The other claims after the host's answer need the same when the box makes them by itself, as the checks that come later (`check_size_after`), counted from when Claude's input row last went (with the input row never gone in the tab, only where the system can't tell); a claim you made by using the tab in the last 6 s doesn't (`user_claim_at`, set by `claim_size_for_you`). When the session has another size, or the screen is smaller, but nobody used this machine since the screen changed, the tab looks again every 2 s (`recheck_size_later`, `SIZE_RECHECK`) while its window is active and the tab has the keys or is in view there (`has_the_keys`, `shows_in_window`), also when nobody has used this machine for more than a minute (`size_recheck` keeps it going when `may_claim_size` fails). While it looks again, it reads only the idle time and asks the host again only once someone used this machine since the screen changed, so coming back after a long time and only moving the mouse claims the size back within about 2 s, without a click or key in the tab (before 2026-10-18 nothing happened until then). The looking again ends when the tab gives the session its size, has neither the keys nor a place in view, or its window goes to the back. At most every 5 s: a claim that comes sooner happens when the 5 s end, as an idle Claude draws nothing that would ask again (`check_size_after`; a check due sooner replaces one due later), and it waits once for the later end of the two gaps, the one between claims and the one between questions to the host (before 2026-10-18 it waited for one after the other, up to 7 s). A tab counts as one you are in when its window is the active one and it has the keys, or shows there without them, as with the keys in the editor (`may_claim_size`, `shows_in_window`: in front of its pane, in the open terminal panel or a center pane, of the project the window shows), so switching to a window whose keys are in the editor gives the Claude tab in view its size; the looking again every 2 s holds for such a tab too. No tab claims while Zed quits (`workspace::is_quitting`, set in `prepare_windows_to_quit` and cleared when you cancel a prompt there), as Zed brings each window forward then (before 2026-10-18 a window in the back took the session's size that way). When Zed is still running 10 seconds after its windows were prepared to quit, as after a restart that failed, the quitting flag goes again (`QUIT_GIVEN_UP_AFTER`), so the boxes claim sizes as usual. The 10 s timer clears the flag only when no other quit was prepared since (`QUITS`). The host's answer is checked again when it comes: you are still in the tab and the terminal still has the size that was compared. While Zed's connection to the host is away the box doesn't ask, which counts as a host that can't tell (`session_size`; before 2026-11-18 each such question, as for a key typed in the box while Zed connected again, left an ERROR "no remote connection" in Zed's log: four on the MacBook Pro that day). A box just created doesn't ask the host for 5 s, as the tab that just attached gave the session its size, which the host may not tell yet. A claim waits until 1 s after the terminal last changed size, before it looks for a smaller screen or asks the host (`claim_session_size`): a tab drawn for the first time or switched to gives the session its new size itself, and shows its screen of the size before until Claude draws again (before 2026-10-18 the smaller screen check came before that wait, took that screen for another terminal's, and the session changed size two more times). The claim also notes a size change it finds before the screen changed, as for a tab you switch to, so the wait applies there too (before 2026-10-18 such a tab claimed with the size the host still had from before, and the session changed size two more times). When a question shows (see the row about questions), the box asks the host and gives the session its size without that wait. A tab that watches, as another Zed tab shows its session, never claims (`may_claim_size`), as only the owner's size counts with `zed-term`, and one that stopped watching, as it took its session back, waits the same 1 s as after a change of size, before a claim and before it reads a question (`took_back_wait`, since 2026-11-15): `zed-term` gives the session this tab's size as it takes it over, while the host still tells the other tab's size for a moment and the screen is the one drawn for it, and a claim then gave the session a row less and back, so that Claude drew it two more times. When the host says the session has this terminal's size but the screen can't be read (`prompt_shown` and `Screen::Other`), as after a window in the back was resized to exactly the session's size and shows the screen of before laid out again, which Claude draws again only after a size change, the box still gives the session its size, so that Claude draws again. It does that once until Claude's input row shows again, as a panel such as /help reads the same, and only a redraw that happened counts (`redrew_unreadable`). After the 0.4 s only the rows the terminal had come back (`extra_rows`); the rows hidden are those the box read meanwhile on Claude's screen at the shorter size, plus, in the alternate screen, the row that comes back empty under it until Claude draws again (before 2026-10-18 the whole earlier clip came back, and a hidden row count of 0 from before showed the input row for a frame). The row goes at the bottom and the terminal keeps its rows on its bottom edge, so while it is gone, a short conversation (`is_short_conversation`: Claude's banner at the top, where Claude draws such a conversation) gets a row less hidden too (`row_less`), and doesn't move down a row for the 0.4 s. While the row is gone and the screen isn't Claude's input row, the rows hidden stay as they are (`set_clip`), as the screen is still the one Claude drew for the other terminal's size, and showing its bottom rows moved the conversation up for the 0.4 s. | `a_tab_you_use_gives_the_session_its_size_again`, `a_short_conversation_stays_while_the_box_gives_its_size`, `a_tab_that_just_got_its_size_waits_before_it_claims`, `a_tab_that_takes_its_session_back_waits_before_it_claims`; the host check: checked end to end |
| A new tab opens | The sidebar list takes the focus at the click (a click on "+" would leave it in another tab's box), and again once the project is activated (which focuses its center pane); keys you type while the tab is set up (`typed_ahead`, also Backspace, Shift+Enter, and an Enter after some text) go into its box once it is there, on a line of their own and without the Enter when the box got a draft back; the box gets the focus as soon as the tab is there. The sidebar takes these keys before anything in the window gets them (a keystroke interceptor), wherever the focus went meanwhile (the new project's center pane, the shell its terminal panel brings back, the dialog saying Zed connects to an SSH host), unless the sidebar's search field has them or a dialog of the project in front takes them. While a connection prompt of the window's front project holds the keys, of Zed's connection dialog or of another dialog that shows one, such as Remote Projects (`remote_connection::prompt_holding_keys`: the prompt holds them only while the project its dialog shows on is in front, and what makes the dialog says which, `RemoteConnectionPrompt::show_on`; a prompt that doesn't know holds none, as git's worktree picker's; of two, the one that asked first keeps them), as it asks something, such as a password or whether to trust a host's key, or within 10 s of an answer while Zed connects on (`ANSWER_HOLDS_KEYS`), as what you type then is the password again (`holds_the_keys`; a connection stuck there, as at "Starting proxy…", doesn't hold them longer, and none holds them once its connection is gone, as a dropped connection can leave its question showing), its answer has the focus, whatever moves it away (a tab that opened and focused its box, a tab from last time, a click on a row whose tab is open, a switch of projects): the prompt takes it back once the move is done (`RemoteConnectionPrompt`, `on_focus_out`), as an input method such as Pinyin takes the keys of a text field before Zed sees them, and after a switch back to its project the sidebar gives it the keys instead of a Claude box. A key typed anywhere else is moved there too (`prompt_holding_keys`, first in `type_ahead`), typed into the answer while it asks and dropped while Zed connects on, and the message box takes no text while such a prompt holds the keys (`set_input_enabled`, checked as the box draws), as an input method can type into the box in the moment before the prompt takes the focus back; the box takes text again once it draws again after the prompt stopped holding the keys (the 10 s after an answer ended, or its connection ended, up, failed or cancelled), as on the next key, a click or a focus move into it (panes and docks keep their drawing otherwise); text an input method commits into a Claude tab's terminal in the moment before the dialog takes the focus back is dropped too (`on_text`), so it reaches neither the box nor Claude, so none of a password reaches a box, a terminal or the opening tab, and an Enter sends nothing to Claude (`RemoteConnectionPrompt::type_into_answer`; before, on 2026-10-19 for a while, a password typed after such a move, with an input method, or after an answer went into a Claude box or to the opening tab, and before that keys on the sidebar's list after a click went to the tab). An Enter or a paste typed elsewhere is dropped (the clipboard may hold the password; you paste into the prompt once it has the keys), and a key that goes to such a prompt during an opening tab's key hold leaves the tab nothing of what you type, Enter included: what you typed ahead and its Enter are dropped, with a note ("What you typed while Zed connected wasn't kept for the tab, as it may have been your password."), also for another's dialog, as while the dialog only said Zed connects you may have typed the password early; it doesn't go to the clipboard either, which other devices and clipboard managers read (`after_a_key_for_the_prompt`). For the dialog of the one folder opening, the one the click with the keys waits for (`waits_for_its_open`), the hold stays and the tab takes no more keys (`typed_ahead_closed`), so a later click still wins over the open; for another's dialog the hold ends and the tab opens behind. An Enter on the sidebar's list then does nothing (`test_a_prompt_in_another_dialog_holds_the_keys_too`, `test_a_key_for_the_opens_own_prompt_keeps_the_open_and_takes_no_more_keys`; on 2026-10-19 for a while what you typed before the prompt went to the tab, which sent it to Claude when it opened, and two opens' dialogs counted as the open's own). Remote Projects marks, each time it draws, the one prompt it shows (`mark_shown_prompt`): the selected host's, or the one of the server being added; every other connecting host's holds no keys (`RemoteConnectionPrompt::hide`, `show_on`). A prompt that asks while its project is behind takes the keys once you are back; commands with Cmd, such as Cmd+W, Cmd+Q or Cmd+1, go on where they were typed. A click on a session while the dialog asks leaves the keys in it; unless it is the dialog of the one folder opening, the one the click waits for, the click's hold ends at once and its tab opens behind without the keys, and so does a hold when you type into another's dialog that asks. When the open's project is the one in front, the keys go back where they were after activating it took them (`test_a_password_never_reaches_a_box_or_terminal_under_the_prompt`, also for the focus, `test_a_dialog_holds_the_keys_only_while_its_connection_runs`, `test_a_password_prompt_in_the_back_leaves_the_keys_to_the_opening_tab`). A connection dialog that only says Zed connects lets the opening tab take the keys, as its field isn't drawn then (`test_a_connecting_dialog_leaves_the_keys_to_the_opening_tab`; before, on 2026-10-19 for a while, such keys were lost). While any connection dialog of the project in front asks, also one that doesn't know its project, as git's worktree picker's, what you type doesn't go to the opening tab (`connecting` holds only while its prompt holds no keys). Other dialogs of the project in front, as its Disconnected overlay, keep their keys; a dialog of a project in the back, as its Disconnected overlay or a connection asking for a password there, isn't drawn and takes none (`test_a_dialog_of_a_project_behind_leaves_the_keys_to_the_opening_tab`, `test_a_password_prompt_in_the_back_leaves_the_keys_to_the_opening_tab`; before 2026-10-18 such an overlay stopped the sidebar from taking the keys, which then went to the new project's center pane or shell, and before 2026-10-19 a password prompt of any project kept the keys, and what you typed for the tab was lost); for at most 30 seconds, after which keys are no longer taken but what you typed until then still goes to the box. An Enter splits the text: what came before it is sent, what you typed after it stays in the box, and Backspace doesn't reach into the part already sent. Enters after the first one, which sends, become new lines of the next message (one with nothing typed since the first is dropped), the same whether the Enter reaches the sidebar's `confirm` binding or its keystroke interceptor (`enter_typed_ahead`). When the start fails, what you typed goes to the clipboard (see "A start fails"). Tabs from last time that open meanwhile take none of these keys, except the tab that had the keys at quit, which gets what you type while it comes back after a restart. After a restart, the tab from last time that was in front takes the focus when its project shows and nothing has the focus, or only a tab of its pane that went behind another, or Zed focused its terminal. A tab from last time takes the keys you type while it opens only when you haven't opened a session in any project of the window since it came back (`clicked_workspaces`) and its project is the one the window shows; before 2026-10-18, once a click elsewhere had finished, a tab of another project reopening took what you typed in the project you were in and sent it on Enter. A click that only brings an existing tab forward ends the earlier click's hold on the keys too (`end_key_hold`; the earlier click's hold on the tabs from last time lasts until its project is known, `click_start`): what you typed for the tab still opening goes there, and the keys you type after the click go where you are (`test_a_click_on_an_open_tab_ends_the_hold_on_the_keys`). A click's open that ends after a later click, on a tab already open or one that opened sooner, adds its project but leaves you where the later click put you, with the keys where they were: the sidebar notes the project in front and what has the keys after each click, each switch of project, and as you type or click outside the sidebar (noted again once a key did what it does, such as switching tabs or closing a dialog), also within one project (`front`, `note_where_you_type`; not while a tab opening takes what you type or the keys are in the dialog of a connection the sidebar's opens make, `keys_in_passing`, `keys_in_opens_dialog`; in a dialog that was there before, the keys are where you are, and the sidebar notes them), and the first time the slower open brings its project to the front, puts that one back at once (`keep_later_click_in_front`, judged once per project of the folder per open, `judged_folders`: after the devbox restarted, the project whose server is gone, which the open shows first for Zed's connection dialog, and the new project taking its place are judged each; before 2026-10-19 the first used up the judgement and the new project stayed in front over a later click): a switch you make to it yourself later stays, and so does the project when the latest click waits for that same folder (`folder_wanted`). It also gives the keys back if the opened project's center pane took them as it restored its editors (`test_a_project_opened_for_an_earlier_click_stays_behind_a_later_one`, `test_where_you_type_is_noted_unless_the_keys_are_in_passing`; before 2026-10-18 the project was put back only once the open had ended, so it stayed in front meanwhile, your own switch to it was undone until the open ended, so was the project a second click on the same folder waited for, and the keys went back to where they were at the last click or switch). A second click on a session of a folder an earlier click still opens, local or on an SSH host, waits for that open (`folder_opens`, `claim_folder_open`) and opens its tab in the project it opened, rather than opening the folder twice; its row says "Zed is still connecting to <host>; this session opens once it is connected." (local: "Zed is still opening this folder; this session opens once it is open."). When the earlier open fails or is cancelled, the waiting click ends with the same error; after 120 s it opens nothing and says "Zed is still connecting to <host>. Try again once it is connected." (local: "Zed is still opening this folder. Try again once it is open.") (`test_a_click_waits_for_its_folder_to_open`). Before 2026-10-18 a local folder could open twice, and on an SSH host the waiting click opened the folder itself after 120 s or after the earlier open failed. What you typed for a tab still opening is given to that tab, or on failure put on the clipboard with its notice, only by that tab's own open, not by a tab from last time that shares its click's number. Any click that brings an existing terminal forward ends an earlier click's hold on the keys: a linked tab, a terminal found by its pid, or an SSH terminal found by its title (`end_key_hold`). A click anywhere in the window outside the sidebar ends the hold the same way, at the mouse down, except a click that leaves the keys in Zed's dialog of a connection the sidebar's folder opens make, in the project in front, as into its password field (the dialog covers the project, so any click on it does), which keeps the hold (`keys_in_opens_dialog`); the click is judged once the keys moved. A dialog that already showed when those opens began, as of the project in front reconnecting while the open needs no dialog of its own, is another's (`dialog_before_opens`, noted when `folder_opens` goes from none to one), and a click in it ends the hold. A later click on a session of a folder still opening waits for that open (`claim_folder_open`), and the open's dialog is its too (`test_a_click_in_the_connection_dialog_keeps_the_hold_on_the_keys`; before 2026-10-19 such a click ended the hold also in the open's own dialog, and the project went behind once connected; then for a while any dialog of the window counted, also one in the back that reconnects or one you switched away from, and the hold went on for up to 30 s; after that any dialog of the project in front counted, and then the dialog that showed at each click counted as another's, so the second click's hold ended when you typed the password and the project went behind). Otherwise the click ends the hold: what you typed stays for the opening tab, the keys you type after go where you clicked, and the open leaves you there, as after a later click on another session (`mouse_down_outside`, `test_a_click_outside_the_sidebar_ends_the_hold_on_the_keys`; before 2026-10-18 the sidebar went on taking the keys for up to 30 seconds). A click that opens another tab while an earlier one still opens keeps what you typed for the earlier one for its tab (`left_typed`, by its click's start): its box gets it once it opens; only when that open ends without taking it does the text go to the clipboard, with "What you typed for the tab that was opening is on the clipboard." (`release_left_typed`, `test_a_new_click_keeps_what_you_typed_for_the_tab_before`). A click on an open tab ends the earlier click's hold on the keys, but not its hold on the tabs from last time, which lasts until that click's project is known (`click_start`). | `test_enters_typed_while_a_tab_opens`; the rest checked end to end |

### Sending

| Event | What happens | Test |
|---|---|---|
| Enter with text | The message is what the box holds at that moment, and the box empties at once, so what you type next is a new message (the cursor goes to the start at once, `Editor::skip_cursor_animation`, as with `cursor_animation` on its slide back swept a dark band over the placeholder; the same when a message comes back selected); with an image's mention still loading or an image you pasted right before Enter still landing (a file's or folder's mention doesn't wait for its content, which Claude never gets, only its path, also on an SSH host: `a_project_file_goes_by_its_path_without_waiting_for_its_content`; before 2026-10-19 a big file there held the message until all of it came over) ("Pasting the image…" while the image goes in, at most 60 s, after which the message stays in the box with "Couldn't send the message: the image is still loading…", as without it the image would go with the next message; before 2026-10-19 it waited 10 s and then sent the message without it; then "Loading the files…" while a file mention loads), the keys you type meanwhile wait and start the next message once this one is taken, and an Enter among them becomes a new line of that text unless nothing was typed yet; Backspace and pastes then go to those keys too (before 2026-10-19 they changed the message still in the box), and those keys are saved with the draft and count as text the box holds (before, a quit in those seconds lost them); while the message waits for its image, the box takes the keys before Zed dispatches them (`held_keystroke`): typing and Backspace act on the held keys, Shift+Enter adds a new line to them once they hold text, as Enter does, Enter, Escape and the paste key do what they do then, other edits are dropped meanwhile, the Edit menu's Undo, Redo and Cut too (`hold_menu_edit`), as the keys held back are edits: the editor's actions other than Copy, the agent's sends and the history; keys bound to other actions, such as closing the tab, quitting, Ctrl+G, Copy or the sidebar's commands, and the first key of a chord go on, and the keys of a chord go on once it started, as Cmd+K W (`held_keystroke` looks up the key's bindings) (before 2026-10-19 edits such as Ctrl+K, Tab or Cmd+Z changed the waiting message, and for a while every other key was swallowed); the held keys are saved with the draft a second after they change; when another window's box of the session sent this same message while this one waited for its image or files, as the shared draft can be in both, this box empties and sends nothing (`sent_elsewhere`); only a send after this box's message started waiting counts (`held_since`; before, a message sent the same an hour earlier made this one go nowhere); Zed keeps the last 8 sends of each session, as a hash of what the box held (`SentMessages`, `SENT_MESSAGES_KEPT`, `identity_hash`), and a box whose message waits checks them all when its wait ends, comparing the box's text with what the other box's held when it sent (`SentMessage::text`), as an image still loading reads differently in the two, also when you stop the waiting message with Escape, as it comes back into the box (`cancel_send`, `drop_sent_message`), and isn't emptied meanwhile by `drop_message_sent_elsewhere`; a paste or drop of an image or file says "The image before is still pasting. Add this one again once the message went." (`IMAGE_STILL_PASTING`), and pasted text goes to the held keys with its line breaks and tabs; an Escape then brings the message back with those keys on a line of their own after it (`release_held_keys`); the editor takes no characters meanwhile (`Editor::set_expects_character_input`), as an input method such as Pinyin would type them into this message before the box sees them (they come as plain letters then). It is pasted as Claude reads it and Enter is pressed: mentions become `@relative/path` (relative to the project folder, where Claude runs; a worktree has the same layout), symbols `@path#La-b`, pasted images go to `$TMPDIR/zed-uploads/` here, or on the SSH host to `$TMPDIR/zed-uploads-<uid>/`, which only your account can read (`umask 077`, the folder mode 700; the upload fails when another account made the folder: `stored_files_only_their_owner_reads`; before 2026-10-23 the host's other accounts could read `/tmp/zed-uploads`) (`remote_upload::store`), and become `@path`. A message that ends with a mention gets a space after it: Claude's file list opens for a mention at the end and would take the Enter. When Claude still holds the message in its input row 0.8 s later and never showed that it worked on it, Enter goes again (twice at most): for a message that ends with an image's file name Claude first checks whether it names the image on the clipboard ("Pasting…" in place of its footer, a second or more for a big image) and drops an Enter that comes meanwhile, so the box waits until "Pasting…" is gone (at most 5 s) before it looks, and that screen counts as Claude's input row, which stays hidden; whether Claude took the message comes from the screen only, as the session's registry still says busy for a moment after a turn that the message waited for; a message Claude put back after a stop, such as an Escape in the terminal, does not go again, nor while the terminal has the focus; a long message Claude folded into "[Pasted text #1 +3 lines]" counts as held too. A message starting with `/` closes Claude's command menu with Escape before the Enter while Claude is idle, as the menu would run its first match ("/co" would run /compact); the next message waits until those keys went, counting the keys still to go (`menu_keys_left`, at most 2 s), as it would cancel them; after a command it waits as the "Text waits in Claude's input row" row says, as a message pasted before Claude ran the command goes on after the command, as its argument; when Claude's input row shows exactly the last message sent, a command sent less than 10 s ago (as it can still show it over SSH after its Enter went), the message goes without the space that keeps it apart from text waiting there (before 2026-10-18 a second command sent right after a first went as " /clear", which Claude gave to the model). "Uploading…" shows meanwhile. | `mentions_read_the_way_claude_does`, `a_final_mention_gets_a_space_so_enter_sends`, `the_box_sends_and_hides_claudes_input_row`, `a_message_right_after_a_command_goes_without_a_space`; end to end over SSH |
| How a message goes into Claude's input row (2026-11-21) | With a space at its end, which Claude drops when it takes the message (`submit`): what stands right before the cursor decides what Claude's Enter does. After a backslash it starts a new line, and after a word that opens one of Claude's lists (":hea" its emoji, a mention its files) it takes the list's first entry. The sweep of 2026-11-21 (Claude Code 2.1.330) found "say only B1\" kept in Claude's hidden input row as a first line and joined by the next message ("say only B1\n say only B2"), and "say only CO1 :hea" changed to "say only CO1 ❤️" and joined by the next one. Pasted with the space in a terminal outside Zed, both reached Claude as written ('say only B1\\' and 'say only CO1 :hea' in the transcript). A command (text starting with "/") keeps its own way, Escape closing Claude's menu before the Enter, and the preview's input is zsh's; both go without the space. In pastes of at most two lines and 400 characters each (`paste_pieces`), all written at once: Claude folds a paste of more than about three lines or 800 characters into "[Pasted text #1 +3 lines]" and gives the model a `<pasted_content>` block with none of your words outside it (the sweep: 4 lines of 273 characters, 9, 15 and 41 lines and one line of 1573 characters went so; one line of 714 characters as text). In such pieces 41 lines (2594 characters), one line of 6014 characters and 2873 Chinese characters reached the model as written, each within 0.2 s of the write; a tab character comes as four spaces, which is Claude Code's own doing: "a\tb" pasted in one piece in a terminal outside Zed is "a    b" in the transcript. No paste holds an image file's extension whole (since the evening of 2026-11-23, `paste_pieces`): a piece ends two characters before the end of each ".png", ".jpg", ".jpeg", ".gif" and ".webp", in any case, whatever follows it. Claude Code 2.1.330's paste handler (read in its bundled script) takes each line of a paste, whole, or in the parts that a blank before a path divides it into when each of them is a path, and reads as a file every one that, without its blanks, the pair of quotes around it and the backslash before an escaped character, ends in one of those extensions, whether the file exists or not. A paste with such a line goes into Claude's input row only when the read is over: the pastes written behind it are there first, and the Enter that came meanwhile is dropped. The owner's message of 2026-11-23, 19:20 on the Mac mini (session 3702e178), two pasted images in its first two lines and a line of text ("hacker： @/tmp/zed-uploads-1000/image-…-0.png \nnormal usage: @/tmp/zed-uploads-1000/image-…-1.png \n\nadd these images to that"), went as pastes of which the first ended with the second image's name: Claude's input row held it with its last line first, the box didn't know that row as its message, the session's transcript never had it, and the four messages he sent behind it came back (the dead end, below). In a terminal outside Zed, with his two screenshots (90 KB and 395 KB) and the pastes and Enter in one write as the box wrote them, 10 of 11 shapes of message stayed in the row: his, "what is this @/tmp/…-0.png", "look at pimg.png", "look at @pimg.png", "./pimg.png", a quoted "my pimg.png", two image lines and a line of text, images on lines 2 and 5 of five, "look at pimg.JPG" and five lines with the image at the end; only "see /tmp/…-0.png and tell me" went. Cut inside the extension, 11 of 11 went at their Enter, as written. In a real Zed over SSH (`a_message_with_images_in_its_first_lines_goes_once`): his message sent while Claude was idle, one of the same shape from a box that held two pasted images while Claude worked ("Sends when Claude is done", pasted at the turn's end, as his was), 10 other shapes and an image pasted between two lines of text were each in the transcript once, as written, 0.2 s after the send where that was timed, with no `enter-again` and the next message alone behind each; main's build (caa669037c) in the same scenario left 5 of the 13 in Claude's input row with "Sent, Claude hasn't shown it yet" (his message both ways, in the row as 'add these images to that hacker： @/tmp/…-0.png normal usage: @/tmp/…-1.png'; two image lines and a line of text; images on lines 2 and 5 of five; the image pasted between two lines) and sent 6 with a second Enter. A mention is read when the message is sent, so its image is attached to the message as before (the transcript's `attachment` line of type `file` behind it), up to a size that is Claude Code's own: 262,144 bytes. Claude Code 2.1.330 in a terminal outside Zed attached the image of a mentioned file of 262,144 bytes and not of one of 262,145 (a review, 2026-11-24; typed key by key the day before, 90 KB and 200 KB yes, 300 KB, 394 KB, 800 KB and his second screenshot, 395 KB, no, 20 s after the Enter); for a larger file the model has the path in the text and no picture, on every build of the box (known gap 87). `a_message_with_images_in_its_first_lines_goes_once` mentions a file of each of the two sizes and asserts both, the image attached and the image not attached, so that a Claude Code that changes this is noticed. Whatever follows the extension, because the limit of 400 characters can end a piece right behind "shot.png" in "shot.png, and", which is the end of a line for Claude. Not cut: a message of nothing but image files' paths (`names_images`, below), and a name with a backslash inside its extension ("shot.p\ng"), which Claude reads without the backslash and nobody writes. The first line of a message of several lines keeps its indentation, as Claude Code keeps it ("    indented first\nsecond" pasted there is so in the transcript); until 2026-11-21 the box cut it off with the empty lines before it (`for_claude_input`; one line is trimmed at both ends as before). Whether Claude took the message is read from a screen newer than the paste (`submit`): over a connection whose screen lags, the one read right after the write is from before it. Claude's input row shows the message from when it first shows there (also the end of a tall one, and "[Pasted text #1 …"), and that alone moves nothing (since 2026-11-22): the box never takes a message back into itself because time passed, presses no second Enter for it, and types nothing into Claude's input row but the message and its Enter. When the row still shows the message 5 s after the paste (`CONFIRM_GIVES_UP`), the bottom row says "Your message is still in Claude's input row", for as long as the row shows it and the box has the keys (`still_in_row`): a note, nothing else, which goes with the first screen that shows the row without the message (`still_in_row_now`). After those 5 s the box no longer waits for a sign that Claude took the message. The next message is pasted only once some screen has shown the one before, in Claude's input row or taken (`pasted_unshown`, since 2026-11-23; a screen drawn after the tab's connection was made anew counts too): until then it waits. What ends that wait is the screen Claude draws when the box asks for one (`REDRAW`, since the evening of 2026-11-24). 15 s after the paste (the 5 s the box waits for a sign, and `READY_TIMEOUT`), where the box sees Claude's input row, it writes Ctrl+L, once in a wait: Claude Code draws its whole screen again and leaves its input row and the cursor in it as they are, and as the key is written behind the paste, the screen it draws for it is drawn after it handled the paste. Then, once output has come since the key and the terminal is at rest for half a second (`OTHER_TEXT_SETTLE`), the row decides. Empty, or text that is no part of the pasted message: no screen will show that message as the box wrote it, the box stops waiting for it (`stop_waiting_for_last_paste`), what the row holds comes out of it as other text does, and the message goes, without its Enter (`enter_after_echo`): the Enter follows once a screen at rest shows the message alone in Claude's input row, as the echo of the message itself is the one screen that is certainly newer than all the box wrote (`enter-again` with `echo-first` in the usage record). With text before or behind it in the row it gets no Enter and stays there, and the bottom row says "Your message is still in Claude's input row" as soon as that screen is at rest. Until the end of 2026-11-24 text behind it counted as other text: with "zzz" typed in another terminal within 0.4 s of the paste, Claude's row held "say only VI1 zzz", the bottom row said nothing for 3 to 5 s and then "Text waits in Claude's input", and Enter in the empty box sent the two as one, 2 tries of 4 (a third review). And a message that is let go and comes back before its paste, as with "Claude's input row holds text that didn't go away", leaves nothing for a later one, which goes with its Enter (`enter_after_echo` stayed set until some message was pasted, the same review). The pasted message whole: the rule below (`BeforeSend::Shown`). A part of it: the message may still be coming in, and the next one waits while the part changes, with "Sends after the message before it" in the bottom row; a part that has stood unchanged for 5 s since the key (`ASKED_SCREEN_COMES`) is text that stays, and goes into the history like other text. No output at all within 5 s of the key: the message comes back into the box with "Couldn't send the message: Claude's screen doesn't answer: the connection may be down. Send this message again once it is back; Ctrl+G shows the terminal". Nothing of that stays with the tab: sent again, the box asks again at once. While output still comes, the message waits; one sent later than 15 s after the paste gets the key at once. The usage record has a line for the end of each such wait (`screen-asked`). What Ctrl+L does in Claude Code 2.1.330, in a terminal outside Zed (2026-11-24; `ctrll.py`, `ctrll2.py`, `ctrll3.py` and a review's `probe_k.py`): at the input row, empty, with text, with the cursor in the middle of the text (a letter typed afterwards went in where the cursor was), in shell mode, with a command's menu open and in vim's insert and normal mode (the mode and the cursor stayed), it writes 1700 to 1850 bytes, "ESC[2J", "ESC[H" and the rows of the screen, with no "ESC[3J", and the screen reads the same but for two hints that go ("◐ medium · /effort" at the right, "← for agents" in the footer). While Claude works it writes 3000 to 3800 bytes, and the turn and a message in Claude's queue go on as they do without the key. At a question (the first, the second and the text entry of AskUserQuestion under the cursor, with text typed into the entry), at the question of auto mode's safety check, at the panels of /model, /effort, /config, /help and /status, in the lists of /resume and of Rewind and in the history search (Ctrl+R) it writes nothing, or under 120 bytes, and nothing changes: the entry under the cursor, the typed text and the panel stay. Two terminals attached to one session both take keys, and the key typed in one draws that one again and leaves the other's screen alone; a tab of the sidebar that only watches takes its session back before a message goes, as before. So the key closes, picks, moves and types nothing on any of these screens. The box writes it only where its own picture is Claude's input row; where Claude shows a panel, a list or a question that the box's picture is behind of, no answer comes and the message comes back with the note above. A plain permission question for a tool was not made (the stand-in for the model leads to the safety check's question instead). What you see of it in the tab: Claude clears and draws the visible rows once, in one write of about 1.8 kB, and the two hints go. The terminal's history is as long afterwards as before (48 rows before the paste and 48 after the two messages behind it, in a tab of the sidebar, which shows the session through `claude attach` and has no scrollback of the conversation). Whether the eye sees a flicker was not recorded, and a Claude that runs in a terminal by itself, where the conversation is the terminal's scrollback, was not measured in Zed. What is still a guess: over a link that is many seconds behind, output from before the paste can still be on its way when the key is written, and a gap of half a second in it passes for rest; the box then decides on a screen older than the paste. With the first build of the key, which wrote the message and its Enter in one write as ever, that joined two messages: over 150 ms and 200 kbit/s with the link's queue filled by eight transfers of 700 KB, output from before a kept paste came 15 to 20 s after it, behind the key, the box took it for Claude's answer and saw an empty row, and Claude got "[Image #1] /…/nope-de1.png say only LK0a" as one message when the paste's echo came, 39 s after it (`lagkept.py`). Since the Enter waits for the echo, such a message stands in Claude's row behind the earlier text, unsent, with its note, until it is sent or cleared in the terminal (Ctrl+G). Two things can still join then: a message taller than the row shows counts as alone by its end, and a command goes with its own keys. How it got here. On 2026-11-23, from the morning on, a message behind a paste no screen had shown came back after its 10 s with "Claude hasn't shown the message before this one yet", and so did every message after it for as long as the tab lived when no screen ever showed the paste as the box wrote it: the owner's four that evening behind the message of two images (above), the last three 10 s after each send, with Claude idle and, after his Escapes, its row empty. That evening's fix let the message go when the 10 s were over, whatever the terminal had got, and a review the next day found three ways in which that was wrong. Over 150 ms and 200 kbit/s shared with two other sessions the terminal drew the end of the turn before 0.3 s after a kept paste and then nothing until that paste's echo came, 21 s after it and 2 s after the next message had gone into the row the box took for empty, and Claude got the two as one message ("[Image #1]/tmp/…/nope-de1.png say only DE0x0"). Behind a message of 120 lines at 250 ms and 80 kbit/s the next message took the half of that message in the row for someone else's text and came back with "Claude's input row holds more text than it shows" (`messages_sent_right_behind_a_long_one_are_never_joined_to_it`, round 0 of one run). And with all packets lost for 22 s from the Enter on, a message sent again 3 s later was pasted into the stalled connection after 15.1 s, and Claude got it twice. The rule of the morning of 2026-11-24 took no screen for newer than the paste unless output came 5 s or more after it, and sent the message back without it. An idle Claude draws nothing by itself (0 bytes in 8 s in a terminal outside Zed), so with the row emptied by two Escapes in another terminal 1 s after a kept paste, a message sent 8 s after the paste came back after 10.3 s with "The connection gives no sign of the message before this one", and again each time it was sent, 3 times of 3, until Ctrl+G; and "alpha", a word of the kept paste, typed into the emptied row from another terminal, held the next message for 90 s with "Sends after the message before it" and no end (a second review that day). The box also stops looking for a sign of its message once it gave up waiting for one (5 s) and a screen drawn since the paste, at rest for half a second, shows Claude's input row with text that is neither the message nor a part of it: the bottom row then says "Text waits in Claude's input" with Ctrl+G, where it said "Sent, Claude hasn't shown it yet" until the tab closed, and the next message takes that text out into the history. A part of the message doesn't count, as it is the message still coming in (120 lines were not all in the row 5 s after they went, at 250 ms and 80 kbit/s). In a real Zed (`text_claude_keeps_in_another_form_doesnt_block_the_tab`, which makes such a row with two image paths of which one file exists: Claude attaches that one, keeps the other as text and drops the Enter, "[Image #1] /tmp/…/nope-de1.png") the note came 5.1 s after the send and the two messages sent behind it reached Claude alone, the first after the text went into the history; main's build (caa669037c) said "Sent, Claude hasn't shown it yet" and the next message was back in the box. With the key, in a real Zed (2026-11-24): that review's state, the row emptied by two Escapes in another terminal 1 s after a kept paste, and a message sent 8 s after the paste: it went 7.3 s after its Enter, 16.7 s after the paste, without coming back, the box having asked once, Claude's screen having come to rest with an empty row 0.6 s later and the message's echo 0.5 s after that, and the message behind it went at once, 2 rounds of 2 (`an_idle_claude_with_an_empty_row_takes_the_next_message`). "alpha" typed into the cleared row: the message waited with "Sends after the message before it", the box asked 15 s after the paste, the word went into the history 5 s later, and the message went 21.1 s after the paste; and with all packets lost for 22 s from a message's Enter on, the message sent 3 s later was back in the box 20.3 s after the first one's Enter with "Claude's screen doesn't answer", went when it was sent again, and Claude had each once (`the_notes_of_a_message_behind_an_unseen_paste`). The reviews' probes with this rule: the state above made with two Escapes, and with Ctrl+U four times, in another terminal: the message went 7.6 s after its Enter and the one behind it at once, 3 cases of 3 (`probe_r.py`); the same sentence sent again into a connection without packets came back with its note, and Claude had it once (`probe_s.py`); and with the link's queue filled by eight transfers, the box took output from before a kept paste for Claude's answer, 4.9 s after the key, and pasted the next message without its Enter: Claude got nothing joined, and Zed made the tab's connection anew 49 s after the paste (`lagkept.py`). And while the row shows the message the box pasted last, which no screen showed taken and no stop brought back (`BeforeSend::Shown`), the next message waits as well, with no key written to the row, and after 10 s comes back with "Claude's input row still shows the message before this one. Ctrl+G shows it: Enter there sends it, Ctrl+U clears a row of it": the screen may be behind a Claude that took the message, and a Claude that kept it shall keep it, to be sent or emptied in the terminal. Other text in the row `take_out_before_send` takes out as before, with Ctrl+U for each row, into the box's history ("The text in Claude's input row is in the history. Up brings it back."), and the message is pasted only once the screen shows the row empty. For a day up to 2026-11-23 the next message went on 5 s after the paste whatever the screen had shown, and cleared the box's own message out of the row like any text. At 250 ms and 80 kbit/s (netem) a message of 120 lines took about 9 s to show whole in Claude's input row: the message sent 0.1 s behind it found the row half filled and came back with "Claude's input row holds more text than it shows" (2 rounds of 3), or was pasted behind the long one 11 s after its Enter, and the model got both as one message of 4247 characters (1 round of 3); and "The text in Claude's input row is in the history" came 5 times in about 14 sends over slow links for a message Claude had, with nothing to take out (a review in a real Zed). A screen counts as showing the row without the message only when it shows the row: a frame the link cut in two (known gap 83) no longer passes for the sign that Claude took the message. And a message that waited for the one before is pasted 0.3 s (`SCREEN_SETTLE`) after the screen showed that one taken at the earliest, the time every screen gets to settle before the row is read for what it holds: what another terminal typed into the row meanwhile shows a frame later over a lagging link (known gap 84). A lone "!" is never pasted (since 2026-11-22, `send_message`, `is_lone_bang`): a message that is nothing but "!", with or without blanks and characters that don't show around it (a zero-width space behind it left the row in shell mode too, one before it left the "!" in the row unsent; U+00AD, U+200B to U+200F, U+2060, U+2061, U+2064 and U+FEFF, in a terminal outside Zed, 2026-11-23), only puts Claude's input row into shell mode, whatever comes after its Enter, so the box tells it by its words, needs no screen for it, keeps it in the box and says 'A lone "!" only opens Claude's shell mode: write the command behind it' for 3 s (a `no-effect` line of `send-message` in the usage record; `zed claude send` answers with an error). In the sweep of 2026-11-21 the "!" stayed in Claude's hidden input row and the next message, "say only SH1", ran there as a shell command; from then to 2026-11-22 it came back into the box by time. In a terminal outside Zed (Claude Code 2.1.330, 2026-11-22) "!" and "!" with blanks behind it left the row in shell mode and the model got nothing; a lone "#", "@", "&" and "?" reached the model as written, and a lone "/", sent as the box sends a command, ran as a command that answers "Commands are in the form `/command [args]`": only the "!" is of that kind. Text Claude keeps that the box can't know by its words takes the way above, which a lone "!" showed in a real Zed with a build that still pasted it, over a good link and over netem with 150 ms and 200 kbit/s (2026-11-22): the box was empty, Claude's hidden row held "!" in shell mode, the note came 5.0 s after the send; Escape in the box changed nothing; Ctrl+G and two Backspaces in the terminal emptied the row. A message that ends with a backslash ("say only B1\") and one that ends with an image's path reached the model as written on both links, a lone "#" on the good one, each followed by the next message alone. Enter goes once more for one kind of message, which the box tells by its words as it tells the lone "!": one of nothing but image files' paths (`names_images`: "./pimg.png", "/tmp/…/a.png /tmp/…/b.png", "/tmp/…/Screenshot 2026-11-23 at 19.20.39.png"). It is the one kind the box pastes with the names whole, for Claude to read the files: Claude shows "[Image #1]" with the image attached for a whole path it can read, and the text for the others; it drops the Enter that comes while it reads, so the message stays in its input row and never goes without a second Enter. That Enter goes once a screen shows the message whole in the row (or nothing but "[Image #…]" there), with Claude idle and the terminal at rest for 0.3 s, however late that screen comes. The message is divided as Claude Code 2.1.330 divides a paste (`path_parts`): each line at a blank before a path ("/…", "C:\…", also behind an opening quote), each part without the pair of quotes around it and the backslashes of escaped characters. Each part has to end as an image file's name and to begin as a path does ("/", "~", "./", "../"), with no mention in it ("/tmp/…/a.png @/tmp/…/b.png" is one part for Claude, and text) and no command's name as its first word ("/review shot.png" goes as a command). So a lone path with blanks in its name, plain, between quotes or with "\ " for each blank, goes whole and becomes an image; for some hours on 2026-11-23 the message was divided at every blank, such a path was cut like a sentence, and Claude got it as text where the build before attached the image (5 forms in a review, 2026-11-24). And a name that begins as no path is cut and goes with its first Enter: a bare "review-img4.png", and a sentence written without blanks that ends with one, as "看这个文件a.png" and "看这个@/tmp/…/a.png", which counted as a path until 2026-11-24 and went as text by the second Enter. From the morning to the evening of 2026-11-23 this held for every message whose last paste ended as an image file's name ("look at pimg.png", "what is this @/tmp/…/a.png", 35 forms tried in a terminal outside Zed); the form of the last paste was the wrong thing to ask, as a paste before it that ends so is late as well (the owner's message, above), and those messages now go with their first Enter. What is certain about the Enter: Claude drops it when it comes in one piece with such a paste, in the same write or in a write of its own right behind it (kept 3 times of 3 each for "look at pimg.png", "look at nope.png", "the file is called shot.png" and "./pimg.png"); written 2, 5, 10, 20, 50, 150 or 500 ms behind the paste it sends the message (none of 3 kept for each of the four, with the file that exists and the ones that don't). The box writes the paste and the Enter back to back. Not known: how often a link brings the two to Claude apart; Claude then has the message at the first Enter, and the second one, pressed for a screen that lags and still shows the message at rest, is one too many and lands on what Claude shows by then (on a question it picks the first answer). The usage record has a line for each second Enter (`enter-again`), which with the time of the message in Claude's transcript tells whether Claude had it by then. In a real Zed over SSH (`messages_that_end_with_an_image_go_once`, 18 forms, each once, 2026-11-24): "./review-img4.png" and "~/review-img4.png" reached Claude as text, and a whole path, two whole paths and a path with blanks in its name, plain, between quotes and with "\ " for each blank ("/tmp/…/Screenshot 2026-11-23 at 19.20.39.png"), as "[Image #N]" with the images attached, each of the seven with one `enter-again`; the eleven others went as written with no `enter-again`: the bare "review-img4.png", "看这个文件review-img4.png" and "看这个@/tmp/…/review-img4.png" among them, the forms with words around the name or a mention, and an image pasted into the box behind words. An image file's whole path, which starts with "/", goes as a message and not as a command. A second reason for the Enter stays: the screen showed Claude's "Pasting…" since the paste and the row still shows the message 0.8 s after it first showed (`KEPT_AFTER`). From 2026-11-22 to 23 that was the only reason, and the box never read that word for "./review-img4.png", "~/review-img4.png", "review-img4.png", "@review-img4.png", "look at @review-img4.png" and "look at review-img4.png" with the file there: none of the six was sent, on a good link, where the build before had sent the first after 1.2 s by its second Enter (a review in a real Zed). Until 2026-11-22 that Enter went for every message the row showed that long, and when the row still showed it 3 s after that Enter with the terminal at rest for 1 s (6 s at the latest), the message came back into the box, with the ones that waited behind it, Claude's input row was emptied, and the bottom row said "Claude didn't take the message. It is back in the box." (`message_not_taken`, since 2026-11-21 for the lone "!"). Over netem with 150 ms and 200 kbit/s a message of 120 lines (4232 characters) showed in the row 0.8 to 1.5 s after it went, and the terminal then got nothing for 2.8 to 4.7 s, while Claude had taken the message 0.43 s after it went (its transcript): Claude's output stood in the link's queue, in the test behind Claude's own request to the model. A gap of seconds in the terminal's output passes for a screen at rest. The second Enter went on that old screen in every round of every run, where it lands on whatever Claude shows by then, and on a question would pick the first answer; in 2 runs of 10 the gap lasted the 3.8 s more and the box took the message back 4.8 s after it went; the next message was typed into it, and Claude got the long one twice (`a_message_over_a_lagging_connection_goes_once`, always its first round; with the rule of 2026-11-22 it passed 20 times in a row). In the owner's use of that day, 148 messages on two Macs, the take-back never fired once. A mark typed behind the message's Enter, a space Claude drops from a message's end, whose echo proves a screen newer than the Enter, was built that day and not shipped (branch box/lag, 6ca50afdab and 6ca0fa08b4): taking the mark out with Ctrl+U removed text typed into the same session from another terminal (3 of 3 in a real Zed: the model got "nal goes on, say only OT1"), and the next message waited 8.6 to 10.5 s for the screen to show the row without the mark, or came back into the box. The message counts as taken once it showed in the input row and is gone, Claude starts to work where the screen at the paste showed it idle, the conversation above the input row shows it one more time than before the paste (`shown_as_message`, as Claude's queue does while it works), or the session's transcript has it (`in_transcript`, the store's `prompts`); a message the transcript has never comes back. Without any sign for 5 s (`CONFIRM_GIVES_UP`) the box stops waiting. When the terminal has shown nothing at all in those 5 s, as over a connection that stalled, the bottom row says "Sent, Claude hasn't shown it yet", and once the tab's connection was made anew since, "Claude hasn't shown your message", whose detail says that the message may not have arrived and that Up brings it back; the box goes on looking for a sign, without pressing Enter again or taking anything back, and the note stays until one comes, the next message goes or Claude is stopped, 5 minutes at most (`sent_unshown`, since 2026-11-22: the second review lost all packets for 8 and 20 s right after Enter, the box was empty and silent meanwhile, and a hurried user would have typed the message again) (`a_send_the_terminal_answers_nothing_to_says_so`). For some hours on 2026-11-21 the box decided at once ("works") and after 0.3 s (an empty input row), both from before the paste on a lagging screen: over netem with 150 ms and 200 kbit/s the paste's echo came later and stood for a second, the box took the message back though Claude had it, 4 times of 7, and Enter sent it twice; with 150 ms alone a lone "!" came back without the second Enter and the note (the review of that day). A command takes no part in these waits: nothing of it is remembered as pasted, and the message behind it waits as before for a screen drawn after the command's Enter that shows Claude's input row without the command, a question, or for /exit the list of sessions (`command_entered_at`, `shows_command_taken`). A command gets a second Enter in one case, told from the screen and not by time (since 2026-11-23): its input row shows the command with an empty line under it (`ends_with_empty_line`) on a screen at rest for 0.3 s, and the Enter goes once. The box writes a command as a paste, Escape, which closes Claude's menu, and Enter, 150 ms apart; when Escape and Enter reach Claude closer together, as on a busy machine, Claude reads them as Alt+Enter, a line break, the command stays in the row and its panel doesn't open, and Enter once more runs it (Claude Code 2.1.330 in a terminal outside Zed: the two in one write, all three in one write, and 20 ms apart; apart by 150 ms the panel of /effort opened). The row then shows the command, an empty line and Claude's footer, with Claude's menu closed, and stays so. An Enter too many would land on the command's panel, where Enter saves what the panel offers (/model: the model under the cursor as the default for new sessions), so the Enter waits for a screen at rest, as the two for images do. Until 2026-11-22 the second Enter by time covered that; for a day without it, the regression on a machine with six test windows at work left "/effort" unsent behind "/model" once, and "say only A1" behind it (`typed_commands_with_arguments`; 35 runs alone passed). Under that load (the scenario on four slots, `control_scenarios.py` and `box_scenarios.py` on two more) the build without this Enter left a command unsent in 3 of 60 runs, the three in the same moment; with it in none of 360, and in the 300 of them whose log tells, the Enter went once and that run passed. `a_command_whose_keys_reach_claude_in_one_piece_runs` (`box_send_scenarios.py`) pauses Claude's processes for a second at the box's Enter, which makes the case every time: 5 runs of 5 passed, each with this Enter; the build before it failed 2 of 2, "/effort" left in Claude's input row; main's build of 1b3b9abe95 passed 2 of 2 with its Enter by time. A question that shows where Claude was idle at the paste counts as the sign that Claude took a message, also when no screen showed the message in the row. The next message waits until the one before is taken or the box stopped waiting for a sign (`pasted_unconfirmed`); the terminal having the keys ends that wait too. | `a_message_goes_with_a_space_at_its_end`, `a_message_is_pasted_in_pieces_claude_takes_as_typed`, `a_lone_bang_stays_in_the_box`, `a_message_claude_keeps_holds_the_next_one_back`, `the_next_message_goes_once_the_row_shows_without_the_one_before`, `the_next_message_waits_until_a_screen_showed_the_one_before`, `the_next_message_goes_on_the_screen_claude_draws_when_asked`, `the_next_message_comes_back_when_claude_draws_nothing_when_asked`, `the_next_message_takes_out_other_text_on_the_screen_claude_draws_when_asked`, `the_next_message_waits_while_the_terminal_still_draws`, `the_box_asks_for_no_screen_where_it_sees_no_input_row`, `the_next_message_waits_while_the_one_before_is_still_coming_in`, `a_part_of_the_message_before_that_stays_is_taken_as_other_text`, `a_message_that_shows_behind_other_text_gets_no_enter`, `a_message_without_its_enter_and_text_behind_it_is_told_at_once`, `a_message_that_came_back_leaves_the_next_one_its_enter`, `a_row_with_other_text_than_the_message_ends_the_wait_for_it`, `a_row_with_a_part_of_the_message_doesnt_end_the_wait_for_it`, `no_paste_holds_an_image_files_name_whole`, `a_message_with_images_goes_with_one_enter`, `a_message_claude_took_stays_out_of_the_box_while_the_screen_lags`, `a_message_claude_took_stays_out_of_the_box_over_a_gap_in_the_output`, `the_note_of_a_message_still_in_claudes_input_row_goes_with_the_row`, `enter_goes_again_after_claude_checked_an_images_path`, `a_message_of_image_paths_alone_gets_its_second_enter`, `an_image_claude_shows_as_an_image_gets_its_second_enter`, `a_message_claude_takes_gets_no_second_enter`, `these_messages_are_image_paths_alone`, `a_command_and_a_message_go_at_once_behind_a_command_no_screen_showed`, `a_command_claude_read_a_line_break_for_gets_its_enter`, `a_question_no_echo_came_before_shows_the_message_taken`, `a_late_echo_of_a_message_is_not_taken_into_the_box`, `a_message_claude_keeps_is_told_over_a_slow_connection`; `the_end_of_a_message_goes_as_written`, `a_lone_bang_stays_in_the_box`, `long_messages_reach_the_model_as_text`, `a_message_over_a_lagging_connection_goes_once`, `messages_sent_right_behind_a_long_one_are_never_joined_to_it`, `messages_that_end_with_an_image_go_once`, `messages_that_end_with_an_image_go_once_over_a_lagging_connection`, `a_message_with_images_in_its_first_lines_goes_once`, `text_claude_keeps_in_another_form_doesnt_block_the_tab`, `an_idle_claude_with_an_empty_row_takes_the_next_message`, `the_notes_of_a_message_behind_an_unseen_paste`, `a_click_into_the_terminal_during_a_delayed_send_changes_nothing`, `a_question_during_a_delayed_send_leaves_the_next_message_alone` and `a_lone_bang_stays_in_the_box_over_a_slow_connection` (netem) in `box_send_scenarios.py` (e2e, Claude Code 2.1.330) |
| Text in Claude's input row that the box didn't just paste (2026-11-21) | The box takes it out of that row, which it hides, when it knows where the text came from: an event of this box, with a short time in which the text is expected (`take_claude_input`, `input_expected`). Claude puts a message there after a stop (it comes back selected, so that a new message you start typing takes its place), after its list for going back or its search and after Up took its queue back; and you leave text there yourself when you bring the keys back to the box from this tab's terminal, with Ctrl+G, a click or a letter typed there (2 s, `TYPED_THERE_COMES`, as over SSH it shows a moment after you typed it; what the row held when the keys went to the terminal isn't taken, and keys the box brings back itself, as when Claude's input row is back after a question, don't count). Each of these times ends as soon as the screen tells that nothing came, so that what someone types into the row afterwards, in another terminal or on another Mac, isn't taken for Claude's message (since 2026-11-22). After a stop the box takes only a message the session or this box knows (`known_message`), which the stopped message and the queued ones are, within 10 s and until a second after the stop took effect, the screen showing Claude idle after it showed it at work (`PUT_BACK_COMES`): Claude Code 2.1.330 puts the message back in the very frame that shows it idle, and after a stop of a turn that ran a tool it puts nothing back and sends its queue on as the next turn (its output replayed frame by frame). Until then any text in the 10 s counted: the second review stopped such a turn, typed "hello from the other termi" in another terminal 2.5 s later and found it in the box, and Claude got "nal, say only OT3". After the list for going back or the search (3 s, `REWOUND_COMES`), until Claude's input row shows again holding what it held before, for 0.3 s: Claude draws the message in the first frame after the list, so such a row means that the list was closed with Escape. After Up for the queue (3 s), once the queue's rows above the input row are gone, as Claude draws the messages in the frame that takes them out. What stays open: the 2 s after you brought the keys back, in which nothing on the screen tells your text from another's; the 3 s after an Up that took nothing while the queue's rows went the same moment; and the 0.3 s after a list closed with Escape. That is the owner's rule of 2026-10-18 that nothing typed into a Claude tab's terminal stays in a hidden row; Up, Ctrl+Y or Ctrl+S pressed in a terminal you clicked count the same. The text comes into the box when the box is empty, with the cursor at its end, and into the box's history (Up) when the box holds text, which stays as it is; the bottom row then says "The text in Claude's input row is in the history. Up brings it back." (until the evening of 2026-11-21 it went without a word: with "my draft B" in the box, text typed after Ctrl+G was gone when the keys came back). Text from anywhere else stays where it is, and the box says "Text waits in Claude's input", with the button that shows it: someone may be typing it, in a terminal attached to the session outside Zed (`claude attach`) or on another Mac. No timer takes it. For some hours on 2026-11-21 any text that stood there for a second was taken: a reviewer typed "typing in the other termi" in such a terminal and paused, found it cleared and in the box, and Claude got "nal goes on, say only OT1". A message you send still goes alone, see the next row. A tab that watches, or watched when the keys left it, starts no such time, and a tab that stops watching ends it: it can't read Claude's input row meanwhile, so what it finds there once it shows the session is of unknown origin (since 2026-11-22; the second review left "left in the row by the second Mac" there from a second Zed, and the first one, which watched, cleared it as soon as you typed in its box, counting it as typed in its own terminal) (`a_tab_that_watched_leaves_what_it_finds_in_claudes_input_row`). Nothing is taken while a message of the box is on its way or unconfirmed, while keys that clear the row or close a command's menu still go, while the row shows the command sent just before, in a tab that watches, or while you use Claude's own input row after Ctrl+G, which shows then; and the same text isn't taken twice while the row goes on showing it (`last_taken`). The text is taken as it was sent when it is one of the session's last messages or of the ones sent from this box, or several of them in a row (`known_message`; before 2026-11-21 only the last ten sent from this box counted for a stop, so a message sent from another Mac's box stayed after a stop here), as Claude wraps its rows its own way and shows only part of a tall message; other text is taken as the rows show it, a row a line, with "!" before it in shell mode (going back to "! echo hi2" brought "echo hi2" into the box, which Enter sent to the model), and stays in Claude's input row when Claude shows only a part of it ("↓ 21 more" in the rule around the row, seen with 45 rows pasted in a terminal outside Zed), where the box's note tells of it ("Text waits in Claude's input"). The row is cleared with Ctrl+U for each row, and a Backspace in shell mode. Until 2026-11-21 a rule each took the stopped message (`take_back_interrupted`) and, since that day, the one you went back to (`take_back_rewound`), and other text stayed, with the next message following it after a space; the sweep of that day found Up, Ctrl+Y, Ctrl+S, Tab or Right typed into a terminal you had clicked, a stop of a message sent from another Mac, and going back to a message of several lines the box didn't know all leaving text there that went with the next message, a command such as /compact included ("<text> /compact" went to the model). The usage record has `claude-input-taken` (`known`, `into_box`, `after`: stop, rewind, queue, typed-there, send). | `text_in_claudes_input_row_from_elsewhere_stays`, `text_you_left_in_claudes_input_row_comes_into_the_box`, `the_message_claude_goes_back_to_comes_into_the_box`, `a_message_claude_puts_back_after_an_escape_in_the_terminal_comes_back`, `text_in_claudes_input_row_goes_out_of_it_before_the_next_message`; `text_typed_in_another_terminal_stays`, `text_in_claudes_input_row_comes_into_the_box`, `text_left_in_claudes_input_row_with_a_draft_goes_to_the_history` and `going_back_to_a_shell_command_keeps_its_bang` in `box_send_scenarios.py` (e2e) |
| Text waits in Claude's input row when a message goes | What Claude's input row holds at that moment comes out of it first (Ctrl+U for each row, and a Backspace in shell mode, which leaves that mode), so that the message goes alone, and is kept in the box's history, where Up brings it back (`take_out_before_send`, since 2026-11-21), whoever put it there: a message Claude put back after a stop, or text from another terminal or Mac, for which the bottom row says "The text in Claude's input row is in the history. Up brings it back.". While such text, which the box knows nothing of, changed within the last 2 s (`TYPING_THERE`), someone is typing it: the message waits ("Waits while Claude's input row changes") and goes once that paused, so that half a sentence isn't cut off; Escape keeps the message in the box. Text the box doesn't know and Claude shows only a part of ("↓ 21 more" in its rule) is left alone: the message comes back into the box with "Couldn't send the message: Claude's input row holds more text than it shows. Ctrl+G shows it: send or clear it there first", and so does a message when the row isn't empty 3 s after the keys went. The message waits until all those keys went, counting the keys still to go (`clear_keys_left`, at most 60 s, also for the keys of a message the box took back into itself a moment before), as a long message takes many and the last ones would clear the new message too; when the tab's terminal ended, or such keys are still to go after that wait, the message doesn't go and comes back into the box, whose bottom row says "Couldn't send the message. It is back in the box.". Until 2026-11-21 only a message put back after a stop in the last 30 s was cleared, and other text stayed, with the message following it after a space, a rule of the developer's that sent the owner's messages joined (see the row above). While text the box didn't take waits there and the terminal doesn't have the focus, the box says so ("Text waits in Claude's input"). A message waits until Claude's input row has shown for 0.3 s, as it can show for a frame between two screens, and while the screen this moment reads as something else (a question that just came shows only after 0.3 s). When a question shows at the moment the message would go, the message waits behind it as one sent while Claude asks does ("Sends after Claude's question") and goes once Claude's input row is back (since 2026-11-21; until then it came back into the box with "Claude asks something first", which is left only for a question that comes in the very moment of the paste).  Right before the paste the box reads the screen again: a command sent just before can have changed it while the message waited (after /exit Claude lists its sessions, where the message would start a new session; /help shows a panel). On the list it gives up at once, on anything other than Claude's input row or a question after 2 s, and the message goes back into the box with "Couldn't send the message: …". However long ago the command went, a message after it waits until Claude took it: the first screen Claude draws after the command's Enter that shows its input row no longer holding the command itself (text that only mentions it doesn't count), a question, or its list of sessions ends that wait; after /exit (or /quit) only the list counts, as Claude empties its input row a moment before it lists its sessions (`shows_command_taken`) (`note_command_taken`, on every draw; `command_entered_at`), as over SSH the screen from before the command has an empty input row too; an Escape before the command's menu keys went ends the wait as well. Text in Claude's input row after that, which you typed into Claude's own input after Ctrl+G or Claude put back, is then no command to wait for: it comes out of the row and the message goes alone (before, on 2026-10-18 for a while, such text made every later message come back with "Claude hasn't taken the command before it yet") (`text_in_claudes_input_row_goes_out_of_it_before_the_next_message`). Without such a screen within 5 s the message comes back into the box with "Couldn't send the message: Claude hasn't taken the command before it yet", as the host may still run the command, as /exit, whose list would take the message (before 2026-10-18 it went after 1 s when the command still showed, after 5 s without any screen, and waited at all only within 2 s of the command, so a later message over a stalled connection was pasted into the old prompt) (`a_message_long_after_a_command_still_waits_for_its_screen`). Then it waits 300 ms (`SCREEN_SETTLE`), and 300 ms more while Claude still drew in that time, up to four waits in all, as /compact's spinner draws all along, and reads the screen for the paste, as Claude can empty its input row a moment before it shows what the command leads to, such as /exit's list of sessions (`a_message_after_exit_waits_for_what_the_empty_input_row_leads_to`, `a_message_after_exit_waits_while_claude_still_draws`, `a_message_after_a_command_reads_what_the_terminal_shows_now`, `escape_right_after_a_command_leaves_no_wait_for_it`). A message sent within 1.2 s after Claude took a command does those settle waits too (`command_taken_at`, `COMMAND_SETTLE`), as what the command leads to can still come (before, on 2026-10-18 for a while, a message sent after the first empty input row skipped them) (`a_message_sent_after_exit_emptied_the_input_row_waits_for_the_list`, `a_message_right_after_a_command_was_taken_waits_for_the_screen_to_settle`, `text_mentioning_the_command_in_claudes_input_row_doesnt_hold_the_next_message`). Right before the paste, a message with images or files, or a command that waits for that, that finds Claude working by then waits again until Claude is done. | `reads_what_waits_in_claudes_input_row`, `a_message_right_after_exit_stays_out_of_the_list_of_sessions`, `a_message_after_exit_waits_for_claude_to_draw_over_a_slow_connection`, `a_message_after_a_command_claude_never_took_comes_back`, `a_command_waits_again_when_claude_starts_working_meanwhile`; end to end |
| Enter while Claude's input row is not there | The message waits until it shows, at most 10 s (90 s while Claude starts), and the box says "Waiting for Claude…" once it waited a second (`WAITING_NOTE_AFTER`, since 2026-11-19: in a tab opened a moment ago Claude's input row is there and settled within 0.6 s, and the note with the message's row above the text moved the box's top edge up by 23 px and back in that time, `sendlat.py opened` on the test instance on 2026-11-18; what a wait depends on, a question, Claude's work or the connection, is said at once). After the 10 s the message comes back into the box (see "The screen is not one the box knows"); during a question until the question is answered, and the box says to answer it with Ctrl+G; the 10 s count from the answer (since 2026-11-21: until then they counted through the question, and a message that had waited more than 10 s behind one came back with "Couldn't send the message: Claude doesn't show its input row" the moment the question was answered, with Claude's input row already there; twice on a test instance that day, the message sent 12 s before the answer). Escape or the × button keeps the message: it comes back into the box, before what you typed since, or selected when you typed nothing, so that what you type next takes its place. An Enter while a message already waits takes what the box holds as the next message, out of the box (see "Messages that wait" below); before 2026-11-06 it put a new line in the box and the bottom row said "A message already waits for Claude; this one stays in the box until it went." While a message waits, the box looks at the screen every 0.1 s and draws again only when its note says something else (before 2026-11-18 it set the same note and drew the window again each time, ten times a second for as long as the wait lasted, as behind a question nobody answers). | `the_trust_check_at_start_never_takes_the_keys_by_itself`, `a_first_message_waits_for_claude_to_start`, `a_waiting_message_draws_the_box_again_only_when_its_note_changes`, `a_message_says_that_it_waits_after_a_second`, `a_message_sent_while_claude_asks_goes_once_the_question_is_answered`; `a_message_sent_while_claude_asks_goes_after_the_answer` in `box_asks_scenarios.py` (e2e) |
| Enter in an empty box | An Enter for Claude at its input row, read this moment, and in a tab that watches, where it takes the session back. While Claude asks, the Enter gives the question the keys and goes no further (see "Claude shows a question"): the Enter that hands the keys over never confirms an answer, and the next one, typed at the question, does. At a panel or anything else the box can't read as a question it goes nowhere, and the bottom row says where the keys go ("Claude shows something above", Use it, Ctrl+G). At Claude's list of sessions, as after /exit, it goes to Claude, which goes back to the session, as the bottom row says there ("Claude lists its sessions", with "Enter goes back to the session" on hover): the list is no question about your work, and no other key of the box leads back (for a few hours on 2026-11-21 this Enter went nowhere there, with the rule for panels; found end to end that day). While a message waits behind the question it does nothing, as below. Until 2026-11-21 the Enter went to Claude whatever it showed, "such as to confirm a choice", a rule of the developer's: with the keys left in the box, Down and Enter confirmed "1. Yes" of a permission question and of the question to leave plan mode, and "No, exit" of the folder trust check (the sweep of that day, Claude Code 2.1.330). The usage record's three Enters in an empty box after a click on a row that asked (six days up to 2026-11-18) are answered by the question taking the keys on such a click since that day. An image dropped or pasted into the empty box a moment before, still on its way in, is waited for and sent (before 2026-10-19 the Enter went alone and the image stayed for the next message). Also between two waiting messages, while the box waits for Claude to take the one it just pasted (`queue_waiter`): when Claude keeps that message in its input row, which is what makes the wait last up to 10 s, this Enter sends it on (from 2026-11-18, when a message sent in that moment began to go behind the waiting ones, to 2026-11-19 the empty box's Enter was dropped there; found in the review of that fix). While a message is on its way or you edit a waiting one, an Enter in the empty box does nothing. | `the_box_sends_and_hides_claudes_input_row`, `enter_right_after_an_image_dropped_into_the_empty_box_waits_for_it`, `enter_in_the_empty_box_reaches_claude_between_two_waiting_messages`, `an_arrow_or_enter_in_the_empty_box_hands_the_keys_to_the_question`, `enter_in_the_empty_box_hands_the_keys_to_the_trust_check`, `a_question_you_left_for_the_box_stays_left_once_the_box_is_empty`; `enter_in_the_empty_box_goes_back_from_claudes_list_of_sessions`; `enter_in_the_empty_box_hands_over_and_confirms_nothing` and `the_list_of_sessions_goes_back_with_enter` in `box_asks_scenarios.py` (e2e) |
| Enter while Claude works | Claude queues the message and answers after its turn. A command Claude Code runs the moment it comes goes at once too, as typed into Claude Code (since 2026-11-21, `holds_command`, `RUNS_WHILE_CLAUDE_WORKS`): 2.1.330 opens /model, /effort, /status, /usage, /help, /config, /permissions, /tasks, /add-dir, /hooks, /skills, /mcp, /plugin, /theme, /fast and /workflows over its work, which goes on after Escape (the footer keeps "esc to interrupt"), and /exit ends it at once. So do their other names, which the box's menu doesn't list: /cost and /stats open /usage's panel, /settings /config's, /allowed-tools /permissions', /bashes /tasks', and /quit is /exit. A message that starts with a path ("/tmp/x.log look at this") is a message to it (`command_name`). Each was pasted with Enter during a turn on 2026-11-21, in a terminal outside Zed or from the box. Until that day the box held every message starting with "/" until the turn ended: on 2026-11-13 on the Mac mini /model sent while Claude worked came back on Escape twice, and the third Escape stopped Claude to change the model; in the sweep of 2026-11-21 the picker came 12 s after the Enter, at the turn's end. Every other command waits in the box until Claude is done ("Sends when Claude is done"), with the messages sent after it behind it in the box's list, so that Claude gets them in the order you sent them. Claude Code keeps such a command in its own queue until the turn ends (the same day: /agents, /branch, /clear and its other names /reset and /new, /compact, /context, /copy, /diff, /doctor, /export, /ide, /memory, /mobile, /output-style, /plan, /powerup, /recap, /release-notes, /resume and /continue, /rewind and /checkpoint, /scroll-speed, /vim), but takes a message sent after it into the running turn: for a few hours on 2026-11-21 the box sent every command of its menu at once, and a message sent after /clear ended in the conversation that /clear then dropped, the same order with /compact and /context; /cost waited where /usage went (the review of that day). A command of neither list, as a skill's or one of a later Claude Code, waits as the queued ones do, and so does a name that is no command, as "/co" after the box's menu was closed: Claude's menu is open as the Enter comes, Escape can't close it while Claude works, and it takes its first match ("/co" pasted with Enter during a turn ran as /copy at the turn's end); once Claude is idle the box closes the menu first and the name goes as typed. A message with images or files waits until Claude is done as well: queued during a tool call ("Run the shell command: sleep 10"), "what word is in @notes.txt" and "what colour is @red.png" reached the model of Claude Code 2.1.330 as their text alone, inside the running turn ("The user sent a new message while you were working: …"), without the file's content or the image, while the same messages queued during a turn without a tool call started the next turn with both read ("Read notes.txt (1 line)", an image block in the request); the box can't tell which of the two a turn will be (2.1.301 did the same). `/btw <question>`, which Claude answers at once in a panel of its own while it works, went at once before (checked with 2.1.309; `is_side_question`, `a_side_question_goes_while_claude_works`; before 2026-10-23 it waited until Claude was done, which made the side question useless); Escape then keeps the message in the box, selected when you typed nothing since, and a second Escape stops Claude (the box takes that Escape before the editor, which would only drop the selection); when the message waited for a panel such as /help or a question, the second Escape closes it, as Escape in Claude's terminal would. | `escape_and_the_button_stop_claude_while_it_works`, `a_command_claude_runs_at_once_goes_while_claude_works` (until the review of 2026-11-21 `a_command_the_box_knows_goes_while_claude_works`); `commands_go_while_claude_works` and `a_message_after_a_command_claude_queues_goes_after_it` in `box_asks_scenarios.py` (e2e, Claude Code 2.1.330) |
| Messages that wait | Above the text the box lists the messages that wait: the one on its way once it waits for something (a note shows), with a timer, and the ones sent after it, each on a row of its own with its first line and how many images and files go with it (3 rows, then "+N more"); the list grows over the terminal, which keeps its size (see "Claude's input row"). They go one by one in the order sent; a message sent while they go, in the moment the box waits for Claude to take the one it just pasted (0.3 to 10 s, `queue_waiter`), goes behind them (before 2026-11-18 it went at once, ahead of the ones that waited before it; found by reading the code, the usage record of six days has no send behind a waiting message); a message `zed claude send` gives the box goes behind them the same way, and leaves the box's text alone; each waits by its own rules once the one before went (a message with files until Claude is done, plain text at once into Claude's own queue), and one that comes back into the box, as on a question, holds the rest until you send it again. A click on a row puts that message back into the box to edit, before what you typed, selected when you typed nothing; the list shows "Editing in the box; Enter puts it back in its place", and Enter puts it back where it was; the ones behind it wait meanwhile when it is the next to go. Escape while you edit it leaves it in the box as your draft and the rest go on. Escape otherwise, the × button and an Escape in the terminal take every waiting message back into the box, in order, a blank line between two, so none goes behind your back. A command joins no other text, as Claude takes what follows a command's name as its input: when a command is among what waits, or in the box, only the message next to go comes back, alone and into an empty box, as on a click on its row; the others wait behind it, and Enter puts it back in its place, so Claude gets each whole and in the order sent; a second Escape there leaves it in the box as your draft, as while you edit one. With text in the box nothing comes back then, and the Escape does what it does without a waiting message (`take_back_waiting`, since 2026-11-21). Until that day a waiting command and the message after it came back as one text ("/context", an empty line, "say only W3"), and Enter sent that: Claude ran /context with `<command-args>say only W3</command-args>` and the message never arrived (the second review of that day, Claude Code 2.1.330); since the same day a command waits in the box with the messages after it whenever Claude works, so the two meet often. The draft keeps the waiting messages after the one on its way, so a quit brings them back into the box, unsent. `zed claude send --wait` counts them as on their way. | `messages_sent_while_one_waits_go_one_after_another`, `a_waiting_message_edited_in_the_box_keeps_its_place`, `escape_takes_back_every_waiting_message_in_order`, `escape_takes_back_a_waiting_command_alone` (and `a_command_and_the_message_after_it_come_back_whole` in `box_asks_scenarios.py`, e2e), `the_messages_behind_one_you_edit_wait_for_it`, `escape_while_you_edit_a_waiting_message_keeps_it_in_the_box`, `a_command_typed_while_a_message_waits_goes_after_it`, `a_message_sent_between_two_waiting_ones_goes_after_them`, `waiting_messages_leave_the_terminal_size_alone` |
| Enter in a tab that watches, as another Zed tab took the session | The box first sends Enter to the terminal, which takes the session back (see "Another Zed tab takes the session over"), and then waits for Claude's input row as in a tab that just started, as `claude attach` draws the session again (`take_back_watched_session`). Every Enter the box writes in a tab that watches is that Enter and goes through the record it shares with the sidebar's check (`ClaudeInput::write`, `agent_driver::send_take_back`; see "Terminals"): also the Enter before the Escape that stops Claude there, and the Enter of an empty box. Before 2026-11-18 only the Enter before a message did, the day the check came (`f0ca764c0b`); after one of the other two, a session that took more than 0.3 s to come back got a second Enter from the check, which reached Claude: after a stop it sent the message Claude had just put back into its input row again, on a question it confirmed the answer under the cursor (found by reading the code; the usage record had no day with the check yet). An Enter you type into the terminal of a tab that watches, as its last row says to, is noted in the same record (`enter_in_terminal`, `agent_driver::note_take_back`, since 2026-11-19; before, the check sent a second one 0.3 s later when the tab still watched; found in the review of the fix of 2026-11-18). The other order stays: an Enter you type into the terminal after the sidebar or the box sent theirs goes to the terminal as any key does. | `a_send_from_a_watching_tab_takes_the_session_back`, `the_sidebar_knows_of_every_enter_the_box_takes_a_session_back_with`, `the_sidebar_knows_of_an_enter_typed_into_a_terminal_that_watches` |
| Cmd+Shift+Enter (Ctrl+Shift+Enter elsewhere) | While Claude works and no question shows (the Escape would cancel a question that just came): Escape first, then the message once Claude stopped (at most 3 s) and put the message it was stopped on back into its input row (at most 1 s more), which is cleared first so it doesn't go along. Otherwise just the message, as Escape on the folder trust check exits Claude. | Checked end to end |
| The button | Send; Stop (an Escape for Claude) while Claude works and the box is empty; Queue while Claude works and the box has text; off while the box is empty or the terminal has ended. The button that takes a waiting message back (X) is filled like Send, so the button keeps its shape from Send to X to Stop; the tooltips of Send and Queue show the keys as they are bound (`agent::Chat`, `agent::SendImmediately`), and Stop's names Esc (since 2026-11-13). While Claude's input row shows, work comes from the screen; otherwise from the session's registry status, which on an SSH host comes seconds after the screen shows it. | `reads_work_and_modes_from_the_footer`, `a_spinner_above_tells_work_in_a_narrow_tab`; end to end over SSH |
| Escape in the box | An Escape for Claude while it works, also with text in the box, which stays (with text, only on Claude's input row, read this moment, as the box settles on a question 300 ms after it came: on a question the host's status can still say working for seconds, and the Escape would cancel the question) (before 2026-10-18 only an empty box sent it, and with text you had to click the terminal to stop Claude); a command menu, Copilot suggestion or selection in the box closes with the first Escape, and the next one stops Claude. In an empty box also once in the 3 s after a send, before Claude shows that it works (not before Claude's input row ever showed). While Claude is idle at its input row, an Escape in the empty box goes to Claude as typed there, where a second one within about a second opens its list for going back, see the next row, or clears the text its input row holds, which the bottom row tells of ("Text waits in Claude's input"; since 2026-11-21). With text in the box of an idle Claude the Escapes are the box's own, as they are the input row's in Claude: the first says "Esc again to clear" in the bottom row for a second, a second one within that second empties the box, the bottom row says "Cleared: ⌘Z brings it back" (the key of Undo), and Claude gets neither. The keys you press to stop Claude never clear what you wrote, the owner's rule, which comes before what Claude Code does (it clears its input row on the third of three Escapes and on the second of two Ctrl+C while it works): for a second after an Escape or Ctrl+C of the box went to stop Claude (`STOP_REPEATS`, `stopped_just_now`), further ones neither clear the box nor count as the first of two, and in the 3 s after a send the first Escape or Ctrl+C stops Claude also with text typed since the Enter, until that message's turn is known to be over: Claude's screen showed work since the send and its idle input row again, or the host, which said idle at the send, says idle since another moment; and not after a command, which may complete at once with no turn (`sent_turn_may_run`; for some hours on 2026-11-21 the 3 s counted from the Enter whatever Claude did since, and after a reply within them the first Escape pressed to clear "oops" went to the idle Claude as a stop and the next two did nothing, the second review of that day). For some hours on 2026-11-21 the box did as Claude Code: three Escapes 300 ms apart, four 150 ms apart or two Ctrl+C 150 ms apart while Claude worked stopped it and cleared the draft, and after Enter, "oops" and two Escapes over a connection with 300 ms round trip the first Escape said "Esc again to clear" (the review of that day; the owner's Escapes come four within 0.7 s) (`escape_with_text`, `ESCAPE_AGAIN`; Claude Code 2.1.330 drawn in a terminal outside Zed on 2026-11-21: "esc again to clear" showed 0.5 s after the key and was gone after 1 s, a second Escape 300 ms later cleared the row and one 1500 ms later didn't). The first fix of 2026-11-21 sent the empty box's Escape only when Claude's input row read as empty and not in the 3 s after a send, and nothing with text in the box; the sweep of the same day found what that left: with text in Claude's row, as a grey suggestion of Claude's reads too, two Escapes did nothing again; after the one Escape that goes right after a send the next ones were dropped for the rest of the 3 s; and the Mac mini's usage record from 2026-11-14 to 2026-11-21 had 11 Escapes with text in the box of an idle Claude that did nothing (four within 0.7 s on 2026-11-18 at 22:47:44, before the one character was deleted by hand). Before Claude's input row ever showed, an Escape in the empty box on Claude's question (the folder trust check) isn't sent, as it would exit Claude, and the bottom row says so. Until 2026-11-21 an idle Claude got no Escape from the box, a rule from the box's first day meant to keep Escapes pressed to stop Claude from opening that list, and two Escapes in the box did nothing: on 2026-11-21 on the Mac mini, five pairs within 23 s, 146 to 325 ms apart, before going back in the terminal. An Escape after the one that stopped Claude opens no list: in Claude Code 2.1.330 two Escapes 30 or 700 ms apart open it, two 1100 ms apart don't, and one 500 ms after the Escape that stopped a turn doesn't (drawn in a terminal outside Zed). Claude puts the message it was stopped on back into its input row, and queued messages on lines of their own, also after an Escape typed into the terminal, which the terminal tells the box (`InputArea::on_key`, `stop_key_in_terminal`, which hears Ctrl+C as well as Escape, as Claude Code stops on Ctrl+C too and puts the message back, checked end to end on 2026-10-19): while Claude works, or within 3 s of the box's last send before Claude shows that it works, as for an Escape in the box (`an_escape_in_the_terminal_right_after_a_send_counts_as_a_stop`), the box notes the stop as after its own Escape (`note_stop`), and a message waiting in the box comes back into it, as after the box's first Escape; only the window where the Escape was typed acts on it, and in the terminal's vi mode the keys stay in the terminal and the box hears none. An Escape or Ctrl+C typed into the terminal while Claude works, or within 3 s of the box's last send, counts as a stop, also at a menu of Claude's input row (as "/he" after Ctrl+G), where it may only close the menu: a stop taken for none would send a waiting message after the one Claude put back, while one too many only brings the waiting message back into the box (`an_escape_in_the_terminal_stops_claude_also_at_its_menu`; for a while on 2026-10-19 the terminal reported no keys after Ctrl+G, then any text there counted as no stop, and then text that looked like a menu counted as no stop, and a mention picked with Tab looked like one). A stop right after a send counts once, as in the box (`escaped_after_send`). When the screen stays the same through the stop, as when the message on its way showed in Claude's input row, the box takes the put-back message all the same (`a_message_put_back_on_the_same_screen_comes_back`) (before 2026-10-19 such a put-back message stayed in Claude's hidden input row and went with the next message, as Claude got "… P1 say only P2", and then for a while the box guessed the stop from the screen and missed a stop within 2 s of a send); within 10 s of a stop from the box, an empty box takes them back from there (also a message taller than Claude's input row shows, of which only its end is on the screen), selected: arrows to edit them, typing to write a new message in their place. With text in the box, that text stays as it is and the box clears what Claude put back from Claude's input row, where it would go along with the next message; the box's history (Up) keeps it (before 2026-10-18 it stayed there and, after 30 s, went with the next message). While Claude shows a question or a panel the box settled on (0.3 s after it came), Escape goes to it also with text in the box, which stays: it closes the panel or cancels the question, as the bottom row says on hover ("Escape to close it") and as Escape does in Claude Code (since 2026-11-21; until then only an empty box sent it, and with a draft in the box the Escape did nothing, found by reading the code). Not before Claude's input row first showed, where the question is the folder trust check (the bottom row says "Escape would exit Claude here: Ctrl+G to answer it"), and on Claude's list of sessions the Escapes with text are the box's own, as at an idle Claude. A question that came in the last 0.3 s while Claude works gets none with text in the box, and the bottom row says "Claude asks something this moment: Escape again cancels it". What an Escape does in each state is the table in "Keys". | `escape_and_the_button_stop_claude_while_it_works`, `escape_stops_claude_also_with_text_in_the_box`, `escape_with_text_closes_a_question_the_box_settled_on`, `an_escape_right_after_one_that_closed_a_panel_stops_nothing`, `escape_in_a_tab_that_watches_goes_to_no_question`, `two_escapes_at_a_picker_leave_claude_working` in `box_asks_scenarios.py` (e2e), `escape_with_a_draft_closes_the_question` in `box_asks_scenarios.py` (e2e), `a_message_claude_puts_back_after_an_escape_in_the_terminal_comes_back`, `an_escape_in_the_terminal_brings_a_waiting_command_back`, `a_message_put_back_after_a_stop_does_not_go_again`, `escape_with_text_leaves_a_question_that_just_came`, `escapes_at_an_idle_claude_go_to_it`, `two_escapes_clear_the_text_of_the_box`, `the_keys_that_stop_claude_leave_the_text_of_the_box`, `after_a_turn_that_is_over_the_keys_are_for_the_text`; end to end: `box_keys_scenarios.py two_escapes_clear_the_box` |
| You go back to an earlier message with Claude's list for going back (two Escapes, in the box or the terminal, or /rewind) | The list and the question after it ("Restore conversation") show in full and take the keys, as any question (`shows_rewind` tells them by the title "Rewind" under their border). Claude then puts the message you went back to into its input row, to be changed and sent again. The box hides that row, so the message comes into the box, with the cursor at its end, and goes from Claude's input row (since 2026-11-21; `take_claude_input`, the rule of "Text in Claude's input row that the box didn't just paste" above, which acts at once here): text that comes into Claude's input row within 3 s after the list last showed (`REWOUND_COMES`) and wasn't there before it. It is taken as it was sent, from the session's last 100 messages and the ones sent from this box, as Claude wraps its rows its own way and shows only the end of a tall message. With text in the box, that stays, the message only goes from Claude's input row, and the box's history (Up) has it. Until then the message stayed in Claude's hidden input row as text of Claude's own, which the next message follows after a space: on 2026-11-21 on the Mac mini, after going back to an earlier message, the message written next reached Claude with that one before it, and the one written after the next going back with both. A message the box doesn't know, as one older than the last 100, comes as its rows show it, a row a line (the rows don't tell where Claude wrapped a line, see [Known gaps](#known-gaps)); one Claude shows only a part of stays in Claude's input row, where the box's note tells of it ("Text waits in Claude's input"). The usage record has `claude-input-taken` with `after` "rewind" (`known`, `into_box`). | `the_message_claude_goes_back_to_comes_into_the_box`, `escapes_at_an_idle_claude_go_to_it`, `the_list_for_going_back_is_told_by_its_title`; `going_back_brings_the_message_into_the_box` and `going_back_in_the_terminal_brings_the_message_into_the_box` in `box_scenarios.py` (e2e, Claude Code 2.1.330) |
| Shift+Tab | Shift+Tab for Claude: its next permission mode, while Claude's input row shows (idle or working). On a question or panel nothing goes and the bottom row says "Claude asks something above: Ctrl+G to use Shift+Tab there": Claude takes the key for the mode only at its input row (Claude Code 2.1.330: on a permission question it turned the first answer into "Yes, and tell Claude what to do next" with a text field and left the mode as it was, on a question of Claude's it did nothing). In the moment before the input row settled it says "Claude's input row isn't ready: press Shift+Tab again", and in a tab that watches, where the key shows the session here, "Showing the session here: Shift+Tab again for the next mode". Until 2026-11-21 the key did nothing in these states, in silence (found by reading the code); each is in the usage record as `no-effect`. The mode tag opens a menu of the modes, see "Commands, mode and model". | `the_box_sends_and_hides_claudes_input_row`, `keys_that_cannot_go_say_why` |
| Ctrl+B in an empty box | Ctrl+B for Claude, which moves the shell command it runs to the background ("ctrl+b to run in background"); a background session, shown with `claude attach`, does that only on a second Ctrl+B whatever its hint says, so the box sends a second one 0.15 s later there. With text in the box it is Claude's too while Claude works and its screen says "ctrl+b to run in background" (the key context `background`): Claude moves the command with text in its input row as well, and the text stays (Claude Code 2.1.330; with nothing to move, its Ctrl+B moves the cursor left, as the editor's does in the box on the Mac). Until 2026-11-21 Ctrl+B with text was the editor's key whatever Claude ran (found by reading the code). | `ctrl_b_moves_a_running_command_to_the_background_also_with_text`; end to end: `box_keys_scenarios.py background_keys` |
| Up and Down in an empty box, or while it shows a message from the history | While Claude asks and no message of the box waits, Up or Down in the empty box gives the question the keys and goes on to it (see "Claude shows a question"). While Claude holds messages in its queue, which the row under the queued messages above its input row tells ("⎿  Queued · ctrl+x ctrl+s to send now"), or the hint in its empty input row ("Press up to edit queued messages", which Claude Code 2.1.330 shows only while `queuedCommandUpHintCount` of its settings is under 3, and which alone told until 2026-11-21) (`claude_has_queue`), Up in the empty box goes to Claude as its own Up (since 2026-11-21): Claude takes the messages out of its queue and into its input row, from where they come into the box at once (`take_claude_input`), so the message you make of them takes their place, and emptying the box withdraws them, as in Claude. Until then Up showed the box's copy from its history and Claude's queue kept the message: in the sweep of 2026-11-21 "say only W4", taken so and sent again as "say only W4 changed", reached Claude twice, and emptying the box withdrew nothing. Otherwise the messages you sent in this session, latest first: the ones sent from this box, then the store's `prompts` that aren't among them (all of a local session; on an SSH host those in the end of the transcript that is read). Editing one makes it a new message. Down in an empty box that shows no message from the history is Claude's (`key_for_claude`): it selects what Claude's footer offers ("↓ to manage" its background tasks, Enter then opens them, and what you type instead goes as a message), at Claude's input row only, read this moment, as the Enter of an empty box (`key_at_input_row`): on a question the box's keys answer nothing; until 2026-11-21 it did nothing. Claude's own Up also has the messages of the folder's other sessions and the drafts two Escapes cleared (its history file on the host); the box's stays the session's own, and Undo brings a cleared draft back (known gap 75). | `up_in_the_empty_box_takes_claudes_queued_message_back`, `the_box_sends_and_hides_claudes_input_row` (the box's own history), `claudes_own_keys_go_to_claude`; `up_takes_a_queued_message_back` in `box_send_scenarios.py` (e2e); the store's: end to end |
| A failed upload or paste | The box's bottom row says "Couldn't send the message: …" for 8 s (its messages show there, as a toast in the corner would cover its button); nothing is sent and the message comes back into the box, which the usage record notes with the reason (`bring_back`, see "The usage record"). So does a message with a pasted image that lost its picture after an undo or a cut. Whenever a message comes back with "Couldn't send the message: …" and the box itself had moved the keys to the terminal, as to a panel the message waited behind, the box takes them back (`focus_box_from_terminal`); keys you gave the terminal yourself stay there. An image pasted right before Enter is waited for (the box takes no keys meanwhile). Storing a file on an SSH host gives up after 30 s plus the time the file, sent as base64, takes at 50 KB a second, as a dropped connection would hold it until `ssh` gives up, and its `ssh` ends when it gives up or you cancel the message (`kill_on_drop` in `remote_upload::store`). | `a_send_that_fails_is_in_the_usage_record` (a message that comes back, with its reason in the record); the upload itself: no test |
| Tab in an empty box | Nothing (it would put invisible spaces there; the box stops the action in its capture phase). In Claude Code 2.1.330 a Tab at the empty input row only shows the hint "Use alt+t to toggle thinking"; it takes a grey suggestion where Claude shows one, which the box hides (known gap 74). | `tab_in_an_empty_box_adds_nothing` |
| The tab's task ended (an SSH tab on a Windows host after the connection dropped, one whose session stopped while its connection was away, or one that gave up starting its `ssh` again) | The button is off, the plain send arrow (whether Claude worked before no longer counts), and the box says "Terminal ended" in the error color, without the context; when the session has an id, a Reopen button opens it again as a click on its row in the sidebar does, and the text goes into the new tab's box. | No test |
| The connection is away (an SSH tab on a Unix host whose `ssh` ended with 255 and waits to start again) | The bottom row says "Reconnecting to <host>…" in the warning color, with "The connection to <host> dropped. Claude shows here again once Zed is connected; a message you send waits until then." on hover; a message you send waits with "Sends once the connection is back", also past the 10 s it waits for Claude's input row otherwise, and goes once Claude drew its input row after the `ssh` started again and 1.5 s passed since the start (`RESPAWN_SETTLE`); Escape takes it back into the box. The terminal shows the screen from before at 60%. See "SSH connection drops". | `a_message_waits_while_the_connection_is_away` |

### Keys

One rule for every key of Claude Code, with the focus in the box. Keys that
edit text act on the box's text as they act on the text of Claude's input
row. Keys that Claude takes for itself, whatever its input row holds, go to
Claude as typed into its terminal while its input row shows, this moment,
idle or working (`key_for_claude`, `claude_takes_key`); what they do on
other screens is the second table below. Four of them open a
view of Claude's, and that view takes the keys once it shows, also with
text in the box, which stays, until Claude's input row shows again: Ctrl+O
the transcript, Alt+P the model picker, Ctrl+R the history search, Down
(and Enter) a background task. The box tells each view by what it shows
(`ClaudeView::shows`: "Showing detailed transcript", "Select model" over
"Esc to cancel", "ctrl+s to change scope", "Esc to close") and waits for it
for 3 s after the key; what you type into the box meanwhile ends the wait,
and the keys stay where you type (`awaited_view`, `shows_awaited_view`). A
question, or anything else that comes in those 3 s, is not the key's view
and follows the rule for questions ("Claude shows a question"). For some
hours on 2026-11-21 every key the box sent, also Ctrl+T and Ctrl+L, which
open nothing, gave the keys to whatever showed in the next 3 s that was no
input row: a question that came 2 s after Ctrl+T took them from a box
being typed in, "f2" of the text went to the terminal and picked the
question's second answer (the review of that day, in a real Zed; with a
permission question a digit of the message would approve a tool call). A
view that is no question, as the transcript, takes the keys at once (in
the first end to end run it waited for the host to tell the session's
size, which it is asked only every 5 s, and the keys stayed in the box). A
key that can't go says why in the box's bottom row for 3 s and is in the
usage record as `no-effect` (`hint`). "Claude" is Claude Code 2.1.330, each key
drawn in a terminal outside Zed on 2026-11-21 (160 columns, fullscreen
renderer); until that day the box had only Enter, Shift+Enter, Shift+Tab,
Ctrl+G, Ctrl+X Ctrl+S, Up, Down, Ctrl+B in an empty box and Escape, and the
other keys did Zed's own things on the Mac or nothing (sweep of 2026-11-21,
by reading the keymap). The Mac column is `default-macos.json`; on Linux and
Windows Ctrl+C, Ctrl+O, Ctrl+T, Ctrl+R, Ctrl+L, Ctrl+U, Ctrl+J and Alt+T are
Zed's own keys and Ctrl+X is Cut, so only Alt+P, Alt+O, Alt+M and the keys
without a modifier are bound there; the actions can be bound in a keymap.json.

| Key | Claude | The box | Mac binding |
|---|---|---|---|
| Escape | Works: stops the turn. Idle with text: "esc again to clear", a second within about 1 s clears, Up has the text. Idle and empty: two open the list for going back. Question or panel: cancels or closes it. | The same; what it does in each state is the table under this one. | `editor::Cancel` |
| Ctrl+C | Works: one stops the turn, the text stays, no hint. Idle with text: clears it and says "Press Ctrl-C again to exit". Idle and empty: says the same, and a second within about 1 s ends Claude (in a tab: leaves the session). | Where Escape stops or closes something, the same as Escape (an Escape goes, never Ctrl+C itself). Idle with text: clears the box at once, and the bottom row says how Undo brings it back; not in the second after a key that stopped Claude, where Claude's second Ctrl+C clears its input row. Idle and empty: nothing goes and the bottom row says "Ctrl+C not sent: Claude is idle, and two would exit it". | `claude_sidebar::Interrupt` |
| Ctrl+D | Deletes the character under the cursor; at an empty input row "Press Ctrl-D again to exit", and a second ends Claude. | The editor's Delete; nothing in an empty box. It never goes to Claude. | `editor::Delete` |
| Ctrl+Z | Suspends Claude ("Run `fg` to bring it back"). | Not bound, never sent: a tab has no shell to bring it back from. | none |
| Enter, Shift+Enter, Ctrl+J | Enter sends; Ctrl+J and backslash Enter make a new line. | Enter sends, see "Sending"; Shift+Enter and Ctrl+J make a new line. | `agent::Chat`, `editor::Newline` |
| Ctrl+A, Ctrl+E, Ctrl+F, Ctrl+H, Ctrl+K, Ctrl+Y, Ctrl+W, Ctrl+P, Ctrl+N | Start and end of the line, right, backspace, cut to the end of the line, paste what was cut, delete the word before, up, down. | The same on the box's text, with the editor's actions. | the editor's defaults |
| Ctrl+U | Deletes from the cursor to the start of the line ("ctrl+y to paste deleted text"). | The same; Undo instead of Ctrl+Y. Not bound before 2026-11-21. | `editor::DeleteToBeginningOfLine` |
| Ctrl+_ (Ctrl+Shift+-) | Undo. | Not bound: on the Mac Ctrl+- and Ctrl+_ are Zed's Go Back and Go Forward, in the box as elsewhere, and Cmd+Z is the box's Undo (they were bound to Undo for some hours on 2026-11-21). | `pane::GoBack`, `pane::GoForward` |
| Ctrl+B | Moves the command it runs to the background when its screen says "ctrl+b to run in background", also with text; otherwise cursor left. | Empty box: goes to Claude. With text: goes to Claude while it works and its screen says so; otherwise cursor left. See "Ctrl+B in an empty box". | `claude_sidebar::RunInBackground`, `editor::MoveLeft` |
| Ctrl+O | The detailed transcript ("Showing detailed transcript · ctrl+o to toggle · ↑/↓ to scroll …"); Escape, Ctrl+O or q close it. | Goes to Claude, with or without text; the view has the keys until it closes. | `claude_sidebar::ShowTranscript` |
| Ctrl+T | Shows or hides its list of tasks (nothing shows without one). | Goes to Claude. | `claude_sidebar::ToggleTasks` |
| Ctrl+L | Draws the screen again. | Goes to Claude. | `claude_sidebar::RedrawScreen` |
| Ctrl+R | Searches the messages it remembers ("Search prompts", "⌕ Filter history…"), with the input row's text as the text to search for; Enter puts the chosen one into the input row in place of what was there, Escape leaves the row as it was. | Empty box: goes to Claude; the search has the keys, and the message chosen there comes into the box and goes from Claude's input row, as the one you go back to does (`shows_history_search`, `take_claude_input`, which acts at once after the search as after the list for going back). With text: nothing goes and the bottom row says "Ctrl+R searches Claude's history from an empty box", as the box's text can't be the text to search for and the chosen message would come into a box that holds another. Before 2026-11-21 the key opened Zed's recent projects. | `claude_sidebar::SearchHistory` |
| Ctrl+X Ctrl+K | Stops its background agents ("No background agents running" without one). | Goes to Claude. | `claude_sidebar::StopBackgroundAgents` |
| Ctrl+X Ctrl+S, Cmd+Shift+Enter in an empty box | Sends what it queued right away. | Goes to Claude (Cmd+Shift+Enter with text sends that message right away, see "Sending"; in an empty box it did nothing before 2026-11-21). | `claude_sidebar::SendQueuedNow` |
| Alt+P | The model picker, with or without text, also while it works. | Goes to Claude; the picker has the keys until it closes. Before 2026-11-21 it typed "π". | `claude_sidebar::PickModel` |
| Alt+T | Thinking on or off (on Haiku 5.5: "Thinking can't be turned off for Haiku 5.5"). | Goes to Claude. | `claude_sidebar::ToggleThinking` |
| Alt+O | Fast mode on or off (nothing showed on Haiku 5.5). | Goes to Claude. | `claude_sidebar::ToggleFastMode` |
| Shift+Tab, Alt+M | The next permission mode (Alt+M changed nothing on Linux). | Shift+Tab for Claude at its input row, see "Shift+Tab". | `claude_sidebar::CycleMode` |
| Up, Down | Through its history at the first and last line; Up at an empty input row takes its queued messages back ("Press up to edit queued messages"); Down at an empty input row selects what the footer offers ("↓ to manage"). | Empty box or a message from the history: Up goes to Claude while it has queued messages, otherwise the box's history; Down with no message from the history showing goes to Claude at its input row. With text: the cursor. See "Up and Down in an empty box". | `claude_sidebar::PreviousMessage`, `claude_sidebar::NextMessage` |
| Left at an empty input row | The first says "Press ← again to background…" in a session with a conversation, and a second shows its view of its sessions ("← for agents"; "enter to return", Escape and Right come back too); in a session with no conversation yet, one Left showed it. | The editor's key: nothing in an empty box (known gap 74). In a tab that view is Claude's list of sessions ("Claude lists its sessions"), where the tab loses its link to the session, the box's Escape isn't sent, as it would close the tab, and the Enter of an empty box goes back to the session; the sidebar is the box's view of the sessions. It went to Claude for a part of 2026-11-21, until the end to end run with the other fixes of that day showed this. | the editor's |
| Tab | Takes a suggestion; at an empty input row with none, a hint. | Takes Copilot's suggestion or the menu's entry; nothing in an empty box. | the editor's |
| "?" at an empty input row | A panel of shortcuts under the input row, in place of the footer; the "?" isn't typed. | Typed into the box as text (known gap 74). | none |
| Ctrl+S | Stashes the text ("draft stashed"), and brings it back at an empty input row. | Not in the box (known gap 74). | none |
| Ctrl+G, Ctrl+X Ctrl+E | Opens the input row's text, or a plan, in `$EDITOR`. | Ctrl+G is the box's own key since its first day: it moves the focus between the box and the terminal and shows Claude's input row. Claude's own stays out of reach from a tab (known gap 74). | `terminal::ToggleInputFocus` |
| Ctrl+V, Cmd+V | Pastes an image. | Cmd+V pastes text, images and files into the box, see "Images and files". | the editor's |

Claude's own keys from the box, by what Claude shows this moment
(`claude_takes_key`). They are keys of Claude's input row: on any other
screen the key is that screen's, so nothing goes and the bottom row says
"Claude asks something above: the key wasn't sent" or "Claude doesn't show
its input row: the key wasn't sent", as Shift+Tab does. Claude Code 2.1.330
declines its question on Alt+P, Alt+T, Alt+O and Alt+M (their Escape) and
types the letter; for some hours on 2026-11-21 the box sent them whatever
showed, and Alt+P or Alt+O in the box while Claude asked cancelled the
question, with a draft in the box or without (the review of that day, in a
real Zed; before that day the Mac typed "π" there). Once a question or a
view has the keys, they are typed into the terminal and all go to Claude.

| Key in the box | Claude's input row, idle or working | A question | A panel or list (/help, the model picker, the history search) | The transcript view |
|---|---|---|---|---|
| Ctrl+O | Goes: the transcript opens and takes the keys, and the bottom row says "Claude's transcript: Escape closes it" (Claude's own hint there names only Ctrl+O; letters typed into the view are dropped and "v" opens it in vi inside the tab; until 2026-11-21 the bottom row said "Typing in the terminal", the review of that day). | Not sent; the bottom row says why. | Not sent; says why. | Goes: closes the view. |
| Ctrl+T, Ctrl+L, Ctrl+X Ctrl+K | Go. | Not sent; says why. | Not sent; says why. | Not sent; says why. |
| Ctrl+R | Empty box: goes, the search takes the keys. With text: not sent, "Ctrl+R searches Claude's history from an empty box". | Not sent; says why. | Not sent; says why. | Not sent; says why. |
| Alt+P | Goes: the picker opens and takes the keys. | Not sent; says why (in Claude it would decline the question). | Not sent; says why. | Not sent; says why. |
| Alt+T, Alt+O | Go. | Not sent; says why (in Claude they would decline the question). | Not sent; says why. | Not sent; says why. |
| Shift+Tab, Alt+M | Go: the next mode. | Not sent: "Claude asks something above: Ctrl+G to use Shift+Tab there". | Not sent: "Claude's input row isn't ready: press Shift+Tab again". | The same as a panel. |
| Ctrl+B | Empty box, or with text while Claude's screen offers it: goes. Otherwise cursor left. | Empty box: not sent; says why. With text: cursor left. | The same as a question. | The same as a question. |
| Ctrl+X Ctrl+S, Cmd+Shift+Enter in an empty box | Go. | Not sent; says why. | Not sent; says why. | Not sent; says why. |
| Down in an empty box | Goes: selects what the footer offers; the background task Enter opens takes the keys. | Hands the keys to a question the box settled on, with the Down (`hand_keys_to_question`, see "Claude shows a question"). | The same as a question when the panel reads as one; otherwise nothing. | Nothing. |
| Escape, Ctrl+C | The Escape table below. | | | |

What an Escape in the box does, by what the box holds and what Claude
shows, in the order the box asks (`MessageEditorEvent::Cancel`; one rule
since the groups' fixes of 2026-11-21 were put together). The editor's own
Escape comes first: it closes a command menu, a Copilot suggestion or a
selection, and the box gets the next one.

| State | Empty box | Box with text |
|---|---|---|
| You edit a waiting message | It stays in the box and waits again. | The same. |
| A message waits in the box (on its way, or behind another) | It comes back into the box; the next Escape is for Claude. | The same. |
| Claude works, at its input row | Stops Claude. | Stops Claude; the text stays (the owner's rule of 2026-10-18). |
| The 3 s after a send, before Claude shows that it works | The first stops Claude; the next ones go to Claude as typed. | The first stops Claude, on its input row; the text stays. Once the message's turn is known to be over (Claude worked and is idle again), or after a command: as at an idle Claude, the next row but one. |
| The second after an Escape or Ctrl+C of the box that went to stop Claude | Goes to Claude as typed (it opens no list for it). | It neither clears the text nor counts as the first of two, and the bottom row says "Claude stopped: Escape again in a moment clears the text" (for Ctrl+C: "… Ctrl+C again …"); `no-effect` in the usage record. Each key that still reads Claude as working goes as a stop and starts the second again, and so does each key that falls into it: the run ends a second after its last key (counted from the stop alone, the fourth of four Ctrl+C 0.3 s apart cleared the draft at once, end to end on 2026-11-22). Until the second review of 2026-11-21 the bottom row said nothing. |
| Claude idle at its input row | Goes to Claude as typed: two open its list for going back, or clear text its input row holds. | The box's own: "Esc again to clear", a second within 1 s clears the box, and the bottom row says "Cleared: ⌘Z brings it back"; Claude gets none. |
| A question or a panel the box settled on (0.3 s after it came), or a screen it can't read that has shown for a second ("Claude shows something above"), Claude working or not (`shows_what_escape_closes`) | Goes to Claude: cancels the question, closes the panel. | The same; the text stays. |
| A screen the box can't read that came in the last second, as while Claude draws | Nothing goes; the bottom row says "Claude's screen changes this moment: Escape again once it shows". Until the second review of 2026-11-21 it went as the Escape that closes a panel: after the Enter of a message with a reply at once and four Ctrl+C about 450 ms apart, one met such a screen, and the bottom row then said "Closed what Claude showed: …" with nothing closed. | The same. |
| The half second after such an Escape (`closed_at`, `CLOSE_SETTLE`) | Nothing goes; the bottom row says "Closed what Claude showed: Escape again stops or closes what shows now". The screen still shows the panel for a moment, and Claude, which works on behind it, would take a second Escape as its stop: on 2026-11-21, with /model's picker over Claude's work and text in the box, two Escapes 150 ms apart closed the picker and stopped Claude ("Kept model as Haiku 5.5", then "Interrupted"; the review of that day, Claude Code 2.1.330). | The same. |
| A question that came in the last 0.3 s while Claude works | Goes to Claude as the Escape that stops it (it cancels the question). | Nothing goes; the bottom row says "Claude asks something this moment: Escape again cancels it". |
| Claude's list of sessions | Nothing goes: Escape there ends the list and closes the tab (end to end on 2026-11-21). The bottom row says "Escape would close this tab: Enter goes back to the session", and the Enter of the empty box goes there and does that (see "Enter in an empty box"). | The box's own, as at an idle Claude. |
| The folder trust check, before Claude's input row ever showed | Nothing goes (it would exit Claude); the bottom row says "Escape would exit Claude here: Ctrl+G to answer it". | The box's own, as at an idle Claude. |
| A tab that watches (another tab or Mac shows the session) | While Claude works: Enter, which shows the session here, then the Escape that stops it. Otherwise nothing goes, as the tab drops every key but Enter; the bottom row says "Another tab shows this session: Enter shows it here". | While Claude works on its input row: as with an empty box. While Claude works and the tab shows something else, as a question the other tab has: nothing goes, with the same words in the bottom row (until 2026-11-21 the Escape was written into the terminal; found by reading the code in the review of that day). Otherwise the box's own. |
| Claude starts and shows nothing yet, a preview, a pi session at its input row | Nothing; the usage record has `no-effect`. | The box's own. |

Ctrl+C is the same rule with two differences: with text at an idle Claude it
clears the box at once (with the same "Cleared: …" in the bottom row), and
in the empty box of an idle Claude nothing goes. It stops Claude in the 3 s
after a send, and does nothing in the second after a key that stopped
Claude, as Escape, nor in the half second after an Escape that closed
what Claude showed.

Not pressed on a Mac by anyone as of 2026-11-21: every binding of this table
that is new (Ctrl+C, Ctrl+O, Ctrl+T, Ctrl+R, Ctrl+L, Ctrl+X Ctrl+K, Alt+P,
Alt+T, Alt+O, Alt+M, Ctrl+U, Ctrl+J, Cmd+Shift+Enter in an empty box). Their
actions ran in unit tests and in a real Zed on Linux with Claude Code
2.1.330 through other keys (`~/e2e-sb/scenarios/box_keys_scenarios.py`,
whose slot binds them to Ctrl+Alt keys in a keymap.json; Alt+P, Alt+O,
Ctrl+B, Down and Escape by their own keys). By Zed's rule for bindings
(the deepest context that matches wins, and at the same depth the later
binding in the file) each of them resolves to the box's action, except
while a command menu or @ menu shows, where the keymap's older binding
applies (read by the reviewer of 2026-11-21 in gpui's keymap.rs).

What must be pressed once on a Mac with the Pinyin input method on, as
nobody could try it (read in gpui_macos's window.rs on 2026-11-21):

- Alt+P, Alt+T, Alt+O and Alt+M with Pinyin active and nothing being
  composed. A printable key without Ctrl, Cmd or Fn goes to the input
  method first, and Option+P has the character "π": if Pinyin inserts it
  itself, the binding never runs and the keys type π, †, ø and µ as before
  2026-11-21; if it hands the key back, the action runs. Either the model
  picker opens or "π" comes.
- Ctrl+C and Ctrl+U while a composition is open (letters typed, no word
  chosen). Every key goes to the input method first then; one it doesn't
  take comes back and runs its binding with the composed letters still in
  the box. The box leaves its text alone then: Ctrl+C, Escape and Ctrl+U do
  nothing to it while the editor has marked text (`composing`,
  `the_clearing_keys_leave_the_box_alone_while_an_input_method_composes`).
  To see: that nothing is cleared, and whether the composition goes on.
- Keys with Ctrl go to Zed first while nothing is composed, so Ctrl+C,
  Ctrl+O, Ctrl+T, Ctrl+R, Ctrl+L and Ctrl+U run their actions with Pinyin
  active.

### Images and files

* Pasting an image, or files copied in the Finder, works as in the Agent
  Panel: image creases with a preview. Images also show as thumbnails above
  the text; × removes the image's crease.
* Files dropped on the tab go to the box while it shows, also files dropped
  on the box itself, and the box takes the keys after them, its window
  too, as after a drop from the Finder another Zed window can hold them
  (before 2026-10-19 they stayed where they were, as in the project panel,
  where Enter renames a file); while a shell is in front of a local tab whose
  Claude ended, the terminal gets them, as it gets what you type then. The
  box drawn over the terminal blocks the mouse for what is behind it, but
  not while something is dragged, so the pane's drop target shows over the
  box as over the terminal and takes the drop, also a tab to move or split
  (`a_file_dropped_on_the_box_through_the_window_goes_into_it`; before
  2026-10-19 a drop on the box itself was lost, while one on the terminal
  above it worked). Files dragged from the project panel, or a file's tab,
  are mentioned as @ picks a file (`MessageEditor::insert_dragged_files`),
  so Claude reads them where they are, also on an SSH host, the message
  goes without waiting for their content (`draft_contents_now_without`),
  and a message with them waits while Claude works, as with other files
  (`files_dragged_from_the_project_panel_go_into_the_box`; before
  2026-10-19 they went to Claude's hidden input row, unseen). Files from this computer: images become
  image creases; other files are mentioned by their path. In an SSH session
  such a file's mention is a crease of its own (`LocalFile`), and the file
  goes to the host when the message is sent; only the box's own text names
  such a file, so a mention of the host's file with the same path stays
  that file (`replace_in_own_text`). An image the box can't read as one
  (not PNG, JPEG, GIF, WebP, BMP or TIFF inside, or unreadable) goes to the
  host as a file there (`reads_as_image`,
  `an_image_that_doesnt_read_goes_to_the_host_as_a_file`; before 2026-10-19
  it was dropped without a word); so does an image only in iCloud, which is
  read when the message is sent rather than while Zed waits. A file whose
  mention you cut or undo away and bring back, by an undo or a paste in the
  same box, goes to the host again (`removed_files`,
  `a_file_whose_mention_comes_back_with_an_undo_is_sent_again`; before
  2026-10-19 its raw path on this computer went). A folder from this computer stays out of
  an SSH session's box, which says "Only files go to the host; drop the
  files in the folder." (`FOLDERS_STAY_HERE`; before 2026-10-19 it went in
  and the message failed when sent). So does a file larger than goes to
  the host (20 MB, `remote_upload::MAX_BYTES`, as the file is read whole
  and sent as base64 through `ssh`): the bottom row says "<name> is larger
  than 20 MB, the most that goes to the host." (`too_large_for_host`,
  `a_file_too_large_for_the_host_stays_out_of_the_box`). Before 2026-11-18
  the box took it and only the send said so: on 2026-11-16 a message of
  124 characters with a long recording came back after Enter with
  "Couldn't send the message: … is larger than 20 MB", and went again 16 s
  later without the file. A local session uses the file's own path
  (`dropped_files_are_mentioned_by_their_paths`). A file's
  mention counts wherever it stands, followed by anything, as a "，" or
  more text, which Chinese writes without a space; only where it is the
  start of the longer mention of another file in the box, as `config.yaml`
  in `config.yaml.bak` or `a.txt` in `a.txt,backup`, does it not (before
  2026-10-18 a mention followed by full-width punctuation or Chinese text
  lost its file, which went without its upload, and a comma always ended a
  mention) (`a_files_mention_is_not_the_start_of_another`,
  `a_files_mention_followed_by_chinese_still_counts`,
  `a_file_mentioned_before_chinese_text_stays_in_the_box`,
  `a_file_whose_mention_went_is_forgotten_next_to_a_longer_one`). A file
  dropped or pasted over selected text takes the selection's place, and
  its mention folds there, also in an SSH project (before 2026-10-18, there
  Zed crashed when all of the box's text was selected, as after a message
  came back) (`a_file_dropped_over_selected_text_takes_its_place`).

### Commands, mode and model

* `/` at the start of the message opens the Agent Panel's command menu.
  The commands come from Claude Code's answer to the Agent SDK's
  `initialize` control request, run in the session's folder on its host
  (`claude -p --input-format stream-json ... --strict-mcp-config --settings
  '{"disableAllHooks":true}'`; without the last two it runs the SessionStart
  hooks and starts every MCP server), with no model call and no transcript.
  For a session kept with a worktree that is gone, the command runs in
  the project's folder: it tries the worktree and then the project's
  folder on the host, as the sidebar no longer asks a host whether a
  worktree is there before a tab opens (since 2026-11-19, see "The attach
  scripts"; `lists_in_the_projects_folder_once_the_worktree_is_gone`).
  On a Windows host the folder goes into the PowerShell script as base64
  and the output is read as UTF-8 (`remote::UTF8_OUTPUT`), as PowerShell
  reads a script on stdin in the console's code page (before 2026-10-23 a
  folder with Chinese or Japanese in its name was not found there and the
  project's own commands were missing; `scripts_keep_the_settings_json_intact`).
  The 40 commands only Claude's terminal interface has are added from a
  list of 2.1.301 (`INTERACTIVE_COMMANDS`). Lists are kept per host and
  folder and fetched again after 10 minutes; a list that failed, as after a
  restart before the connection was ready, isn't kept, so the next tab
  asks again. Picking a command without an
  argument sends it, as in the Agent Panel and Claude's own menu; so does
  one whose argument is optional ("[low|medium|high]", "<optional …>"),
  which then shows no hint for it, and `/model`, whose "<model>" Claude
  doesn't need (it opens its picker; before 2026-10-17 it took two Enters).
  While the menu shows and the box holds exactly "/name", an Enter, which
  reaches the box as the menu's confirm action, sends it as typed when the
  name is a command of the menu, also one that takes an argument, as Claude
  runs a command typed in full on Enter and opens its own dialog for the
  argument (/add-dir asks for the path, /effort shows its picker; checked
  in Claude 2.1.302 on 2026-10-18), or a name no command of the menu
  starts with, such as Claude's aliases (/cost), which the menu's fuzzy
  match replaced with another command, and likewise sends the message as
  written when the menu shows for a word starting with "/" that isn't the
  message's first, as a path ("look in /tmp") or a command's input
  ("/add-dir /tmp"), and you didn't move through the menu
  (`sends_typed_slash_word`, since 2026-11-21, as in Claude, where only Tab
  takes the menu's first entry: in the sweep of that day "look in /tmp"
  reached Claude as "look in /autocompact", "say only /etc" as "say only
  /setup-bedrock", and "/add-dir /tmp" as "/add-dir /autocompact";
  `a_slash_word_in_a_message_goes_as_written`) (`sends_typed_command`; the box takes
  `editor::actions::ConfirmCompletion` before the editor, closes the menu,
  `dismiss_menus_and_popups`, and then sends the command or keeps it, see
  below; `a_typed_command_that_takes_an_input_goes_as_typed`). For a while
  on 2026-10-18 a command typed in full that takes an argument became
  "/effort " in the box, as the menu makes it, and a fast "/effort" before
  that went as the menu's /exit. The menu catches up with what you type a moment later, and before 2026-10-18 an
  Enter that came before that took the first command of the list it showed
  for less (/add-dir for "/clear"). While another message still waits to
  go, such a command waits behind it (since 2026-11-06; before, it stayed
  in the box with "A message already waits for Claude", and before that the
  Enter went to the menu, which picked /add-dir;
  `a_command_typed_while_a_message_waits_goes_after_it`). The box
  stops the action last, after the send, as an action dispatched while
  sending let the Enter go on to the editor's next binding, a new line,
  which left an empty line in the box after the command went. (A capture
  of the Enter key itself never ran, as GPUI dispatches a key's bindings
  before key-down listeners.) This doesn't apply when you moved through the
  menu with its keys (`menu_picked`, set by the menu's next, previous,
  first and last actions and cleared when you type), or when you clicked an
  item (the action's `item_ix`): then the item you picked goes
  (`a_command_typed_in_full_goes_at_once`,
  `an_alias_the_menu_doesnt_list_goes_as_typed`, with a plugin's command
  that the menu's fuzzy match picked for /cost).
* Claude's own picker opens with `/model` typed into the box, and takes the
  keys at once (see "Claude shows a question" in the table of the box's
  screens), where Enter makes the pick the default for new sessions and `s`
  keeps it for this session. The box has no model button and sends no `/model <name>`, as
  Claude Code 2.1.301 then saves the model as the default for every new
  session.

### The bottom row

The row under the text has, from left to right, the mode, the model or a
note, a plugin's warning, the context and the button. The box reads little
of it from Claude's status line, which it hides with the input row: the
mode, a plugin's note, and what the session left running in the
background; the numbers come from the session's transcript
(`SessionStats`). In a terminal
of fewer than 24 columns (`NARROW_COLUMNS`) the row leaves out the
context's ring and the Compact button, and the mode button can shrink, so
the button stays inside the box.

* **Mode**: an icon and a word, in a color for how much Claude may do
  without asking: Plan (info), Manual (muted), Accept edits (success),
  Auto (warning), Bypass (error). The footer tells the mode by the first
  word after "⏵⏵" or "⏸", also when a narrow terminal cuts it:
  "⏵⏵ bypass …", or a word cut short such as "⏵⏵ by" (bypass), which
  counts when it has two letters at least and only one mode starts with it
  (`a_cut_mode_is_still_read`); when a terminal of about 12 columns leaves
  only "⏵⏵" or "⏸" of the footer, with at most one letter and an ellipsis
  after it such as "⏵⏵ b…" (`Mode::cut_off_footer`), the mode stays
  the last one read, as for a prompt the box shows the mode read now or
  else `last_mode`, which isn't cleared then (same test), until you change
  the mode from the box: with the footer cut like that the tag then hides,
  as the footer won't tell the next mode (`cycle_mode`); while the footer says "paste again to
  expand", the mode and a plugin's note stay
  what they were, and while Claude shows a question, a list or anything
  else without its footer, the mode stays the last one the footer showed
  (`last_mode`), until a local tab is back at its shell. A click only
  puts the keys into the box, as a click anywhere else in it (`mode-tag`
  in the usage record), and the tag has no hover background; the mode
  changes by Shift+Tab (order manual, accept edits, plan, bypass, auto
  in 2.1.330; `cycle-mode` in the usage record). The tooltip names the
  mode, says what it lets Claude do and shows the key. Not shown once
  the terminal ended. Until 2026-11-22 a click was Claude's next mode,
  and for some hours of 2026-11-21 it opened a menu of the modes; the
  owner chose the click that changes nothing, see the mode tag under
  the known gaps
  (`a_click_on_the_mode_tag_only_puts_the_keys_into_the_box`;
  `a_click_on_the_mode_tag_only_focuses_the_box` in
  `list_actions_scenarios.py`, e2e).
* **Model**: the session's model in the muted color, without "(1M
  context)", which the context's tooltip shows. After it, what Claude's
  footer tells of this session's own work in the background: its shells,
  monitors and workflows and the pull requests it opened, as "Opus 5.5 ·
  1 shell · PR #189" (`footer_extras`, since 2026-11-06; before, a session
  waiting on a background command showed nothing of it in its tab). "← 11
  agents" counts every background session of the host, the same in every
  tab, and stays out, as do the hints. The name is the session's
  model from its transcript; right after `/model` was sent from the box,
  the model in Claude's last answer to the picker ("Set model to …", or
  "Kept model as …" after an Escape), also after /clear until the new
  conversation names a model; when Claude starts or resumes, the model its
  banner names ("Haiku 4.5 · Amazon Bedrock"; a narrow tab puts the
  version on its own row, and a name it cuts or wraps doesn't count; in a
  narrow tab the banner's text wraps and its picture starts a few rows
  under the title, at about 30 columns at the model's row, so the picture
  may be on any of the 5 rows from the title down,
  `reads_the_model_from_claudes_banner`),
  until the transcript names another; else the model Claude's default
  stands for in the `initialize` answer; nothing when none is known. The
  transcript's model shows only once the model list has come, so no raw id
  flashes.
* **Note**: in the model's place while there is one (see the tables
  above): a few words, muted, in the warning color while Claude asks
  something, in the error color for an ended terminal, with an action
  button (Answer, "Use it", Show and Back do what Ctrl+G does; Reopen) and
  the whole sentence on hover.
* **Plugin's warning**: a warning icon while a plugin has a note in the
  footer ("⚠ bedrock-tools: …"); the note shows on hover.
* **Context**: a ring as in the Agent Panel and the percent of the context
  window in use: the tokens in the context when Claude last replied
  (input, cache creation and cache read tokens of the last reply) of the
  window of Claude's latest request in the transcript
  (`claude_sessions::context_window`: 1M for a Claude 5 model, by the
  request's model containing fable, mythos, opus-5, sonnet-5 or haiku-5,
  and for an older one when it asked for the "context-1m" beta, else 200k;
  without a request in the end of the transcript that was read, the same
  by the model its replies name, or 1M when the picked model's name says
  so). Before 2026-10-28 only the beta counted, which Claude Code doesn't
  send for Claude 5 models, so an Opus 5.5 session past 200k tokens
  showed 100%. Muted
  under 75%, the warning color from 75%, the error color from 90%, where a
  Compact button shows while Claude is idle and its input row is empty; it
  sends /compact. The tooltip has the model's whole name, the tokens of the
  window, the turns (only for a transcript read whole, as on this machine)
  and Claude's last finished turn: from the message it got (from you or a
  background task) to its reply that ended the turn, or Claude's own
  "turn_duration" when the transcript has one, with the output tokens of
  the turn's replies, each reply counted once although Claude writes one
  line per block. No ring while the session has no reply yet, in a preview,
  once the terminal ended, and in a terminal of fewer than 24 columns.
* **Button**: see "The button" in "Sending".

* Copilot's suggestion shows in the editor's suggestion color, without
  the "Tab Accept" marker (`Editor::set_show_tab_accept_marker`), which
  would cover the text in a box this small; the height follows only the
  text you wrote, so a multi-line suggestion shows its first line, and Tab
  takes that line only (`editor::AcceptNextLineEditPrediction`). A send
  drops the suggestion for the text that went. The command menu always opens
  above the text, as one below it, with Copilot's strip at its top, would
  cover the box's bottom row when the box isn't at the bottom of the window.
  That strip, the row of the menu that previews Copilot's suggestion,
  pulses only while a suggestion loads (`edit_prediction.rs` in `editor`,
  for every editor, since 2026-11-19). Before, it pulsed whenever there was
  no suggestion, so with the box's command menu open and Copilot idle Zed
  drew the window again every frame: on the test instance, which paints
  on the CPU, Zed took 10 cores for as long as the menu was open, against
  0.3 with the menu closed (`cpu.py` on 2026-11-18; not measured on a Mac).
* Copilot reads the text you write as a string in a short Python script
  that sends it to Claude, which the box doesn't show: `message = """`
  right before your text, on its line, then `"""` and
  `claude.send(message)` after it. Copilot took a message alone for a
  question and went on with Claude's answer ("Sure! Here's …", 7 of 11
  drafts in a check with the real server on 2026-10-20); in the script it
  went on with your words for 9 and suggested nothing for 2. Above it, in
  a `history` list of `("me", """…""")` and `("claude", """…""")`, come your
  last 10 messages and the text Claude wrote last, in the order they came,
  each cut in the middle when longer than 1000 characters, with `"""` in
  them escaped (`copilot_hidden_text`, test `conversation_for_copilot`;
  before 2026-10-20 they came under "## You" and "## Claude" headings,
  with the box's text under a last "## You"). They come from the session's
  transcript as the store reads it (`prompts`, `last_reply` and
  `prompts_after_reply` of `SessionStats`; a subagent's text and tool calls
  are left out, `keeps_the_last_text_claude_wrote`); for an SSH session
  they follow a new reply once the store has read the end of its
  transcript again. A new session, and one after `/clear`, have no
  conversation yet and get the script without `history`. Copilot gets the
  script as text around the box's own in its copy of the document
  (`Copilot::set_hidden_text`, `HiddenText`): its positions are moved past
  the text before, also along the line your text starts on, a suggestion
  loses what it repeats of the script (Copilot replaces whole lines, so it
  starts with `message = """`), and one that would change the script is
  dropped (`test_buffer_hidden_text`). The script stays when the server
  opens the document again for the box's Markdown, which loads after the
  box's editor gave Copilot its text
  (`test_buffer_hidden_text_after_language_change`; before 2026-10-20 that
  copy lost the text before while the positions stayed moved, so a box
  opened for a session with messages got no suggestions until the next
  message). The file name and language Copilot is told don't change what it
  suggests; the text around yours does (a comment telling it not to answer
  and a "## Claude" heading after your text did not help). Copilot's own way
  to add context to a request (`context/registerProviders`) was tried and
  gave weaker suggestions, and none while the box held fewer than 10
  characters, as the server suggests nothing for a document that short.

### Drafts

Unsent text, creases and images are saved per session in Zed's database
(`claude_sidebar_input_drafts`) 1 s after you stop typing, and when the tab
closes or Zed quits if the draft changed since the box last saved it or
its last write failed (`draft_changed`, set again when a write fails, so
closing the tab tries once more), so an untouched box of the same session
in a second window doesn't overwrite the newer draft the other box saved
(nor does a box that emptied itself because the other box sent the same
message, `program_edit`, also when the box emptied itself after its wait,
`sent_elsewhere`, whose draft has that message in its history; such a box
also cancels a save it had scheduled, which would write its older draft
over the one the sending box saved; Zed keeps the last sends of each
session for this, `SentMessages`, and a box counts only a send after it
was made, `created_at`, as one from before can't have been its draft). A draft as the box got it back
(`restored_text`) isn't saved again, as another window's box may have
saved a newer one since, until your first real edit, after which the text
is yours (changing it back to the draft saves it). Drafts
are put back when the sidebar opens the session's
tab again, also after a restart. A tab that opens before the write is done,
such as the new tab of a session opened again from its ended tab, gets the
draft the box kept in memory. A message
that waits for Claude is part of the draft until it goes. When a box sends
a message, a box of the same session in another window that still holds
that message, the draft both had before, empties (`SentMessages`), so it
doesn't go a second time from there. The boxes compare the whole draft as
the box held it when Enter took it (`taken_text`, from `draft_identity`:
its content blocks as JSON, images and mentions included, so two messages
with the same text and different pasted images differ), and an empty box
doesn't count. Only the last message sent counts, with its session, as a
box can hold an older message's text again later. When two boxes of a
session took the same draft to send and both wait, as for Claude to be
done, the box that sends first drops the other's waiting copy
(`drop_message_sent_elsewhere` compares the other box's `taken_text`), so
it goes once (`a_draft_waiting_here_that_went_from_another_box_doesnt_go_again`).
That box then saves nothing of it, unless you typed into it since, so it
doesn't write its older history over the draft the sending box saved, or
delete it.
Closing a tab or quitting saves a box whose draft changed since it saved,
or that holds what you wrote while the saved draft is another box's since
(`saves_on_close`); one that only shows what it got back saves nothing
(`a_draft_another_box_saved_over_is_saved_again_on_close`). The draft also
keeps the last 50 messages sent from the box, for Up and Down after a
restart (an SSH session's transcript is read only at its end). A new
session has no id until it is linked, so what you type before that isn't
saved.

## The command line

`zed claude <command>` drives the sidebar of the running Zed, for scripts,
tests and Claude sessions, as Rex's CLI drives Rex. The `zed` command (the
`cli` binary in Zed.app) sends its arguments to `<Zed data dir>/claude-control.sock`,
which the sidebar opens when Zed starts (`control::start`; Unix only), and
prints what comes back. Zed parses the command, so `zed claude help` always
describes the running Zed. `--user-data-dir DIR` right after `claude` picks
the Zed of another data folder, as for the e2e slots; a path named `claude`
opens as `zed ./claude`. The client never starts Zed: with nothing on the
socket it ends with 4. Over SSH from another machine it runs on the Mac with
Zed, such as `ssh macbook /Applications/Zed.app/Contents/MacOS/cli claude ls`.

| Command | Same as | Notes |
|---|---|---|
| `ls [--json]` | Reading the list | Every session of the store, the list's order first: id, title, host, folder, state (`working`, `needs-permission`, `needs-input`, `idle`, `stopped`, `disconnected`), the unseen mark, and its tab (window, in front, reconnecting). |
| `rows [--json]` | Looking at the list | The rows the front window's sidebar draws (`entries`), with each session's badge. A machine's title tells whether it is folded (`folded`, with `projects`, `waiting` and `working`). |
| `open <session>` | A click on its row (`open_session`) | Returns once its tab is in front, 5 after 60 s. |
| `new <host>:<folder> [--agent claude\|pi\|terminal] [--prompt TEXT]` | The project's "+", or "New pi Session" or "New Terminal" in its menu (`start_new_session`) | Prints the new session's id once its tab linked it, 5 after 90 s with what the sidebar said meanwhile and the new tab's last rows, as Claude's question whether to trust a new folder (where `claude --bg` won't start) or, where `zed-term` doesn't keep the session, the attach script waiting for Zed to draw the tab; `--prompt` then goes through its box. A folder starting with `/` or `~` is on this machine. |
| `fork <session>` | Fork Session (`fork_session`) | Prints the fork's id, as `new`. |
| `send <session> TEXT [--wait] [--timeout S]` | Sending TEXT from its tab's box as a message of its own (`ClaudeInput::send_text`) | The box waits for Claude's input row as it does for you, and the message goes behind the ones that already wait. What you wrote in the box stays there: before 2026-11-19 the command put TEXT in the box and pressed Enter, so a draft typed by hand was gone from the box until Ctrl+Z, and Claude got only TEXT (`draft_send.py` on the test instance on 2026-11-18; `a_message_sent_by_command_leaves_the_draft_in_the_box`, `a_message_sent_by_command_goes_behind_the_ones_that_wait`). In a tab whose terminal ended, or whose Claude ended and left its shell, the command fails with "the tab's terminal has ended" or "Claude isn't running in the tab" (before, TEXT stayed in the box and the command said "sent"), and so it does without a TEXT (before, it pressed Enter in the box, which `zed claude key <session> enter` does in the terminal). The box's text stays as it is only when the message goes. One that doesn't comes back as every waiting message does, into the box and before what you wrote there, a line break between the two (`restore_pending`): when Claude's input row doesn't show within 10 s, when a question shows as the message is about to go, when the terminal or Claude ends meanwhile, and when you press Escape or ×, which take every waiting message back, so that the first Escape of a stop brings the command's TEXT into your draft and the second stops Claude. `send --wait` then finds no message on its way and prints "sent" once the screen is idle. Whether a command's message should rather be dropped with a notice, and the command told, isn't decided (found in the review of 2026-11-19, known gap 53). The message is pasted by the mode the tab's program has set at that moment (`Terminal::paste`), also in a tab Zed hasn't drawn since, as one restored behind another: before 2026-11-18 the paste went by the mode of the last frame drawn, none in such a tab, where a message of several lines would go as one Enter a line and Claude would take each line as a message (found by reading the code; `test_paste_uses_the_mode_set_since_the_last_frame` in `terminal`). `--wait` returns once Claude's turn ended (default 600 s): the box holds no message to send and Claude, which worked since the message went, no longer does, as the box reads it (`turn_is_over`, with the next poll, 0.1 s); a turn too short to show any work is over once none showed for 1.5 s (`TURN_SETTLED`). On a test instance on 2026-11-18, 5 of 5 sends of "Do 4 steps. Then say only W" came back after 0.2 to 0.8 s, with the answer on the screen 2.2 to 2.4 s after the send: the box read Claude as idle in the middle of the turn, in a tab too narrow for Claude's footer (see "Claude's input row", `footer_row_is_whole`). For a day every send then waited for 1.5 s without work, and returned that much after its turn; since the reading holds (2026-11-19) the first rule is back (`a_turn_is_over_once_claude_worked_and_no_longer_does`). Needs a tab. A terminal has no box: TEXT and Enter go into it as typed. |
| `key <session> KEY` | A key in its tab's terminal | `enter`, `escape`, `tab`, `shift+tab`, `backspace`, `space`, arrows, `ctrl+<letter>`, or one character. |
| `capture <session> [--json] [--all]` | Looking at its tab | The screen's rows (with `--all` the scrollback's before them, since 2026-11-05), what its box holds, the box's note, whether the tab waits to reconnect. |
| `wait <session> --until C [--timeout S]` | | `idle`, `working`, `needs-you` (the badges of a session that needs you), `reconnecting`, `connected`, `closed` (no tab), `text=TEXT` on its tab's screen; 5 after the timeout (default 60 s) with the state then. |
| `stop <session>` | Stop Session in the row's menu (`close_session`) | Returns once the session no longer runs, 5 after 30 s. One right after another stops its session too (since 2026-11-19, see "Stop button": the half second a click on a row's Stop button is held back after a row went is for the pointer). |
| `close <session>` | Closing its tab | As closing it with the mouse, so closing an idle session's last tab stops it (see "Closing a tab"). |
| `events [--json]` | | A line for each change of a session's state or tab (`tab-opened`, `tab-closed`, `tab-reconnecting`, `tab-connected`, `gone`), checked every 250 ms, until the client goes. A drop and reconnect between two checks (a reconnect takes about 0.3 s) still shows as both tab events, from the terminal's count of drops (`Terminal::respawn_drops`; before 2026-11-05 such a drop went untold, found by `drop_by_commands`). |
| `help` | | The guide. |

A session is its id or 4 or more characters from its start; more than one
match or none ends with 3. A command acts in the window that shows the
session's tab, else in the front window. Exit codes: 0 done, 1 failed, 2 bad
command line, 3 no such session or more than one, 4 Zed isn't running (the
client's), 5 timed out. Every reply is a line of JSON with `out`, `err` or
`exit`. Tests: `test_zed_claude_drives_the_sidebar`,
`test_zed_claude_says_what_went_wrong`, and `control::tests` (keys, project
names, events, the socket and its mode). The skill
`~/.claude/skills/zed-claude` tells Claude to read `zed claude help`.

## The usage record

Since 2026-11-13 the sidebar writes down what you do in it and what it
shows by itself, so that one can count which buttons, menu entries and keys
are in use, and read how long it took to show what a click asked for. The
user asked for as much detail as is of use; the record stays on the machine
that wrote it (`usage.rs`, `<Zed data dir>/claude-sidebar-usage/<year>-<month>.jsonl`,
on a Mac under `~/Library/Application Support/Zed`). A thread of its own
appends the lines, so no click waits for the disk; a folder that can't be
written is said once in Zed's log.

Each line is one JSON object:

| Field | Content |
|---|---|
| `time` | Local time with milliseconds and the offset from UTC. |
| `kind` | `action` for something you did, `event` for something the sidebar showed or did by itself. |
| `name` | What it was, see the lists below. |
| `via` | Only on actions: `pointer` (a click on a row or a button), `menu` (an entry of a right-click menu), `key`, `command` (`zed claude ...`), `drag`, `pop-up` (the pop-up of a session that needs you). |
| `machine`, `build`, `pid` | The machine's host name, the time Zed's binary was written (the fork has no version numbers of its own) and Zed's process id. |
| The rest | What the action was done to, as it was at that moment. A session: `session`, `title`, `folder`, `host` (none for this machine), `agent`, `status` (`working`, `needs-permission`, `needs-input`, `idle`, `stopped`), `background`, `tab` (it has a tab in this window), `opened` (it is the opened row), `pinned`, `hidden` (`usage_session`). A project: `folder`, `host`, `folded`, `pinned`, `hidden`, and since 2026-11-21 `alone` (the list shows this project alone, with its stopped sessions) and `searching` (the search box holds text). A message box: `session`, `host`, `folder`, `terminal`, `chars`, `lines`, `command` (the slash command the text starts with), `mentions`, `working`, `message_waits`, `queued`, `preview`, and since 2026-11-21 what the box met: `screen` (what it read on Claude's screen: `prompt` for Claude's input row, `question`, `other`), `mode` (the mode its tag shows), `keys` (which of the tab's two places last had the keys, `box` or `terminal`) and `claude_input_chars` (how much text Claude's input row, which the box hides, held); the text itself is in Claude's transcript. |

Actions in the list: `open-session`,
`open-first-match` (Enter in the search box), `open-next-waiting-session`,
`open-session-in-switcher`, `session-switcher`, `stop-session`,
`pin-session`, `unpin-session`, `fork-session`, `hide-session`,
`unhide-session`, `copy-session-id`, `undo-hide`, `new-claude-session`,
`new-pi-session`, `new-terminal`, `fold-project` (a click or Enter on a
header: since 2026-11-16, when the list began to show only running
sessions, it shows the project alone with its stopped sessions, and the
next one shows all projects again; `alone` tells which of the two, and
with `searching` the click does nothing and a `no-effect` event follows;
before 2026-11-16 it folded or unfolded the project), `search-in-project`, `pin-project`,
`unpin-project`, `hide-project`, `unhide-project`, `close-project`,
`copy-path`, `move-project`, `show-more`, `show-less`, `older-projects`,
`fold-machine` (with `host` and `folded`), `new-terminal-in-panel` (a
terminal asked for with `workspace::NewTerminal`),
`show-hidden`, `sort-by-recent` (each with `on`; until 2026-11-16 also
`only-running`),
`add-project`, `add-remote-project`, `search` (every change of the search
text, with `text` and `sessions_shown`; since 2026-11-18 not for a key
that changes only what an input method hasn't confirmed), `clear-search`,
`search-all-projects`, and for the search window (since 2026-11-22)
`open-search-window` (`via` `key` for the action, `pointer` for a click on
the empty search box), `search-in-window` (every change of its text, with
`text`, `projects_shown`, `sessions_shown`, the rows of the first two
groups, and `searches_messages`, whether the transcripts are searched for
it), `pick-in-search-window` (Enter or a click on a row, with `text`,
`group` (`projects`, `sessions`, `messages`), `place` among all rows and
`place_in_group`, both from 1, `picked` (`project` with `folder` and
`host`, or `session` with the session's fields)) and
`show-all-in-search-window` (with `found`), `open-menu` (a right click, with `row`),
`dismiss-pop-up`, the keys `select-next`, `select-previous`,
`select-first`, `select-last`, `select-parent`, `select-child`,
`move-down-from-search` and `cancel`, and `command` (with `argv`).

Actions in a message box: `send-message`, `send-message-immediately`,
`send-picked-command` (Enter on a command picked in the menu), `escape`
(what it did follows from the events after it), `stop-claude` and
`keep-message` (the buttons), `cycle-mode` (Shift+Tab; until 2026-11-22
also a click on the mode tag, by `via`), `mode-tag` (a click on the mode
tag, which puts the keys into the box, since 2026-11-22), `compact`, `note-button` (with
`button`), `paste-files`, `paste-images` (since 2026-11-21: a paste of
images alone, which the editor takes; before, it left no line), `drop-files`,
`remove-image`, `previous-message`,
`next-message`, `copy-claude-screen`, `send-queued-now`,
`run-in-background`, and since 2026-11-21 `keys-to-terminal` and
`keys-to-box` when you moved the keys between the tab's box and its
terminal yourself, with a key (Ctrl+G) or a click (`via`), with `session`,
`terminal`, `screen` and `working`, and since 2026-11-26 `click-terminal`
(a click or the start of a drag on the terminal that left the keys in the
box, or brought them there; a click that gives the terminal the keys, as at
a question, is a `keys-to-terminal` as before),
`copy-terminal-selection` (Copy in the box that copied what the terminal
has selected) and `copy-nothing-selected` (Copy in the box with nothing
selected in the box or the terminal, which copies nothing).

Events: `zed-start`; `terminal-for-panel` (the sidebar started a terminal
for a panel that opened without one, with `folder` and `host`); `status` (a
session's status changed in the list,
with `from`, the session's fields with the new status, and `after_ms`, the
time since the session wrote the change, which on an SSH host includes how
far the two clocks are apart); `tab-linked` and `tab-unlinked` (with
`how` or `why`; the time from `open-session` to the `tab-linked` of the
same session is how long the click took; a preview's tab is linked before
it waits for Zed to draw it, since 2026-11-18, so for one that waited
`tab-open-steps` tells when it showed); `alert` (with `alert`, `sound`
and `pop_up`); `notice` and `toast` (with `text`; a `toast` with
`terminal` and `session` is what a message box said in its bottom row,
since 2026-11-18); `menu-closed` (with
`open_ms` and `picked`: a menu that closes unpicked a few milliseconds
after it opened is what a trackpad click that also scrolls would leave);
`message-submitted` (the box wrote a message to Claude; the time since its
`send-message` is how long it waited in the box) and `message-back-in-box`
(a message on its way is in the box again: with `why`, the words of the
box's bottom row, when the send failed, and without when you took it back
with Escape, the × button or a click on its row; before 2026-11-18 a send
that failed left only its `send-message`, as the one of 2026-11-16 20:37
on the Mac mini, whose reason, a file over 20 MB, was only in Zed's log);
`enter-again` (since 2026-11-23: the box pressed Enter a second time for
what it had pasted; `why`: `names-images`, the message is nothing but
image files' paths (until the evening of 2026-11-23: its last paste ended
with an image file's name, which no other message's paste does since),
`pasting-seen`, the screen showed Claude checking a pasted image, or
`line-break`, a command stayed with an empty line under it, or
`echo-first` (since 2026-11-24), the message went without its Enter behind
a paste no screen had shown, and now shows alone in Claude's input row;
`row`, what Claude's input row showed then: `message`, `images` for
"[Image #1]" in place of the paths, or `command-and-empty-line`;
`after_ms` since the paste, for a command since its Enter; `quiet_ms`,
how long the screen had been at rest; `late` when the box had stopped
waiting for a sign, 5 s after the paste; `chars`; Claude is idle on that
screen, as the Enter goes for no other; a message of Claude's transcript
dated before this line had gone with the first Enter);
`screen-asked` (since 2026-11-24: how a message's wait behind a paste no
screen had shown ended, once the box had asked Claude to draw its screen
again with Ctrl+L; `how`: `row-empty` or `other-text`, what Claude's input
row showed on the screen that came, `part-of-it`, a part of the pasted
message that stood unchanged for 5 s, or `no-answer`, nothing came within
5 s and the message is back in the box; `after_ms` since the key);
`claude-input-taken` (since 2026-11-21: text left Claude's hidden input
row; `into_box` unless the box held text, `known` when the box had the
message as it was sent, `after` what put it there: "stop", "rewind",
"queue", "typed-there" when the keys came back from the tab's terminal,
or "send" when a message cleared it on its way);
`keys-to-terminal` and `keys-to-box` as events (since 2026-11-21: the box
moved the keys itself, with `why`: `question` or `screen` when a question
or another screen of Claude's took them, `input-row-back` when Claude's
input row came back, `typed-in-terminal` for text typed into the
terminal, which goes into the box, `box-took-back` after a send that
failed or at Claude's list of sessions; the keys coming from elsewhere,
as when you switch tabs, leave no line; `note_keys`);
`search-window-messages` (since 2026-11-22: a machine answered the search
window's search of the transcripts, with `text`, `host` (none for this
machine), `sessions_found` there, `in_messages`, the sessions the group
shows by then, none while it waits for the other machines, `still_searching`, the machines that haven't answered, and
`after_ms` since the key, of which 300 are the wait for the typing to
stop) and `search-window-closed` (the window closed without a pick, with
`text`, the last one, and `open_ms`);
`no-effect` (since 2026-11-21: a key or click that did nothing, with
`action`, `why` and what the box met: `screen`, `working`, `chars`,
`keys`; written by `ClaudeInput::no_effect`, which every branch of the
box that leaves a key without an effect calls, by itself or through the
note in the bottom row that tells why (`hint`): an Escape that would
exit Claude, or with Claude's input row not read as idle; Up in a
session with no earlier message, or at its first message; Tab in the
empty box; Shift+Tab at a question or before Claude's input row is
ready; a key for Claude before Claude runs in the tab or while the tab
watches; Down while Claude doesn't show its input row; Ctrl+R with text
in the box; and by the list for a click on a header while a search
shows every project open. Down in the empty box at Claude's input row
goes to Claude, as `next-message` alone, and what Claude does with it
shows only on its screen);
`text-in-claude-input` (since 2026-11-21: Claude's input row, which the
box hides, holds text while no message of the box is on its way, once
for each time the row gets text, with `chars`, `box_chars` and
`terminal_has_keys`; the box takes such text out of the row, which
leaves a `claude-input-taken`, and a `send-message` whose
`claude_input_chars` isn't 0 cleared it on its way (`after` "send");
`note_text_in_claude_input`);
`seen-elsewhere` (since 2026-11-18: the unseen mark of `session` on
`host` went as the host's marks said another Mac saw the turn; the time
since the `status` event of that turn's end is how long the other Mac's
word took, and an `alert` of the session in between means it came later
than the 2 seconds the alert waits for it);
`alert-left-to-other-mac` (since 2026-11-19: an alert of `session` this
Mac didn't give, as another Mac was used later than this one, `used_ms_ago`
before; with `alert` and the session's fields as an `alert` has them; the
Mac that was used has the `alert` itself);
`alert-taken-back` (since 2026-11-19: this Mac gives an alert it left to
another Mac `left_ms` before, as that Mac is used no more and no Mac saw
the turn; with `alert` and the session's fields, just before the `alert`
itself: on the other Mac an `alert` of the session from about `left_ms`
before means that both told you of the turn);
`connect-again`, `tab-ssh-again` and `tab-ended-after-drop` for a dropped
connection; `open-once-connected` (with `session` and `host`, since
2026-11-19: a click made while its project connected again opened its
session now); `stop-ended` (since 2026-11-22: the stop command of
a `stop-session` is over, with `session`, `host`, `ms` since the click, or
since your answer where the sidebar asked first, `failed`, `error` and
`nothing_to_stop`, for a session its host no longer ran, and
`said_stopping`, when the stop took so long that the row came back saying
"Stopping…"; the session left the list and its tabs closed at the start of
those `ms`, and a `status` line and a `tab-unlinked` line tell so); `command-done` (with `argv`, `code` and `ms`);
`tab-takes-back` (a tab in front that watched took its session back as you
use its window, with `session` when the tab is linked, `host`, `why`:
`window-active` or `used-here`, and `watched_ms`, how long it watched in
front);
`project-loaded-behind` (since 2026-11-19: a project loaded behind the one
in front for its tabs from last time, with `host`, `folder`, `after_ms`,
how long the load took, and `error` when it failed);
`project-opened` (since 2026-11-21: a click on a session that runs in a
terminal the sidebar didn't start opened the session's project, with
`session`, `host`, `folder`, `front`, whether it came to the front, and
`after_ms` since the click; such a click leaves no tab, and without this
line `no_effect.py` listed it among the actions with nothing after
them).

Since 2026-11-13 a tab that opens tells how long it took, counted from the
click: `tab-open-steps` (with `key`, `terminal`, `remote`, `reopen`,
`opened_now` when the click also opened the project, and `steps_ms`: when
the project was in front, the terminal panel ready, the `tab` there and its
`box` attached), `tab-first-output` (with `after_ms`, when the tab's
program printed something after the `tab` step; in a tab whose command is
typed into a shell that is the echo of the command) and `input-row-shown` (the
first time the tab's box found Claude's input row, with `after_ms` since
the box was made; its `time` less that of the click is how long Claude's
screen took). Since 2026-11-18 `steps_ms` splits the time between `panel`
and `tab`: on this machine into `shell` (Zed added the shell's tab),
`shell-ready` (the shell said it takes input, or 5 s passed) and `command`
(the command line is made: `zed-term` in place, the script written, and
for a preview the conversation laid out once the tab was drawn), after
which `tab` is the command typed; on an SSH host into `folder` (the host
answered that the folder exists; since 2026-11-19 only in the steps of a
pi session's or a terminal's tab, as the host is no longer asked for a
Claude session's) and `command` (the attach command is
made, with `zed-term` on the host), after which `tab` is the tab Zed added
for it. Since 2026-11-19 the tab of a Claude session of this machine has
`command` and `tab` as one on an SSH host, without `folder`; `shell` and
`shell-ready` are left to the tabs whose command is typed, a preview's,
pi's and a terminal's. On 2026-11-15 a click on a background session of the Mac mini
recorded `"panel":181,"tab":651022`, 11 minutes in which Zed went on
working, and the record couldn't tell which of these waited.

A click on the row of a session whose tab is open left only its
`open-session` before 2026-11-18: 1103 of the 1249 `open-session` lines
in the records of two Macs, so the record couldn't tell how long a switch
of sessions takes. Opening such a session, by a click, Enter, the pop-up,
the switcher or `zed claude open`, now leaves `tab-shown` (with `session`,
`terminal`, `took_back` when the tab watched and got the Enter that takes
its session back, `frame_ms`, the time from the click to the start of the
frame that draws the tab, and `drawn_ms`, the time to the start of the
frame after it, by when the tab was on the screen: gpui tells of a frame
as it starts, and the display's next frame starts 8 or 16 ms after one
that took less; `note_tab_shown`). A window that isn't on the screen
draws no frame, so a `zed claude open` while Zed is hidden records the
time until you look. Each Enter the sidebar sends to take a session back,
for a click or as you use the window, leaves `take-back-first-output`
(with `terminal` and `after_ms`) at the tab's first output once it no
longer watches, that is, once its title is no longer the watching one
(`tab_watches_any`); the Enter of the tab's box leaves none. With
`zed-term` that output is the session's screen: the keeper sends the
screen it has, with the session's title near its end. For a day the
record ended at whatever the tab printed next. A tab that watches a
session at work gets a copy of its screen up to four times a second
(`send_views` in `crates/zed_term`), so the next output was mostly such a
copy and the record under 250 ms however long the session took; and the
script that watches without `zed-term` echoes the Enter (`stty sane`
before its `read`), which gave 0 ms. Of the 952 `tab-takes-back` in the
records of two Macs, 811 were on SSH hosts, where `zed-term` keeps the
sessions. A tab has one such record to write at a time, counted from the
last Enter the sidebar sent it (`first_output_records`, since 2026-11-19).
An Enter can leave its tab watching: one that a network that stands still
holds back, one into a tab whose ssh has ended, or one `zed-term` answers
with "Press Enter to try again". Each key or click 2 s or more after it
sends the next Enter, and for a day each of them left a record of its own
at the one output that showed the session, so one take back counted as
several, with times of seconds to minutes (found by reading the code;
`test_the_usage_record_times_a_click_on_an_open_tab` sends two such
Enters). A record far longer than a take back lasts now tells of an Enter
that didn't take the session, and of how long after it something else
did.

`ready-session` tells of a session started ahead (`host` is empty for one
on this machine, since 2026-11-19): `what` is
`started` (with `job`, `after_ms` since the pointer came to rest, and
`taken` when the click came before the host answered), `failed` (with
`error`), `taken` (with `age_ms`, how long before the click it started) or
`too-old`.

Until 2026-11-21 the record couldn't show a key that did nothing or the
user leaving the box. That day the owner found that two Escapes in the
box opened no list for going back and that the message Claude put back
went along with his next one. The record of the week before had the
Escapes (`escape`, with nothing after them, as for every Escape whose
effect shows only on Claude's screen) and nothing of his way around
them: he went to the terminal and pressed the keys there, and no line
told of the keys leaving the box, of what the terminal got, or of the
text in Claude's hidden input row. A reader of the record had searched it
for actions without effect on 2026-11-19 and found neither. The lines
above (`keys-to-terminal`, `keys-to-box`, `no-effect`,
`text-in-claude-input`, and `screen`, `mode`, `keys` and
`claude_input_chars` on every action of a box) are what that search
needs; the keys typed into the terminal itself are still not in the
record (see the known gaps). The search is a script:
`~/e2e-sb/lab-20261119/no_effect.py <usage files or folders>` prints, by
day, the same action repeated within 2 s in the same state, actions with
no event after them, keys with no effect, the times the keys left the
box and text waited in Claude's input row, and what came within 30 s
after each kind of notice, toast and pop-up.
(`the_usage_record_tells_of_keys_that_leave_the_box`.)

To count what is in use on a Mac:
`jq -r 'select(.kind=="action") | "\(.name) \(.via)"' ~/Library/Application\ Support/Zed/claude-sidebar-usage/*.jsonl | sort | uniq -c | sort -rn`.
An action that never shows in a few weeks of files is one nobody uses
there. Tests keep the lines in memory (`usage::take`):
`test_a_row_under_the_pointer_shows_stop_alone` checks the click on Stop
and a menu's pick, `usage::tests::a_line_has_its_time_kind_name_and_fields`
the line, `test_the_usage_record_times_a_click_on_an_open_tab` the steps
of a tab on an SSH host, `tab-shown` and `take-back-first-output`,
`a_send_that_fails_is_in_the_usage_record` the two lines of a message
that came back. The steps of a tab on this machine have no test: the
tests open no tab with a shell of this machine.

Zed's log tells when the main thread or a background thread was held for
more than 100 ms by one task or action ("New foreground hang detected",
"Background hang detected", "Action hang detected", with the place in the
code that started the task; `crates/zed/src/reliability/hang_detection/logging.rs`,
Zed's own code). Until 2026-11-18 a place was logged once in a run of Zed
and never again: in the logs of both Macs no place had two entries more
than a second apart, in runs of up to 25 hours, so the entries couldn't
tell how often a place hangs. A place is now logged again once a
minute has passed since its last entry. Its hangs within that
minute are counted, and when the minute ends one line tells of them:
"Hang repeated: foreground task <place>, 12 more in the 60s after its
report, the longest for 180ms". A hang that still ran when it was logged
is one hang however long it runs, and "Hang went on: <place> hung for
3.2s" tells its full length when the minute ends. The hangs of a place
are the entries that name it plus the numbers of its "Hang repeated"
lines (`logging::tests`). What the counts leave out is in
[Known gaps](#known-gaps).

The entries and counts of tasks and actions come from what gpui keeps
between two checks, which are a second apart: the five longest polls of
each thread and the five longest actions
(`TaskStatistics::add_yield_timing` in `crates/gpui/src/profiler.rs`,
`ActionStatistics::save_action_timing` in
`crates/gpui/src/profiler/actions.rs`). A hang is longer than 100 ms, so
a thread has more than five in a second only when they hold it for more
than 600 ms of that second, and then its five longest are counted. Until
2026-11-19 gpui chose the five polls by the age of their tasks: the first
poll of 0.1 ms or more after a check and the four after it filled the
five, and after that a poll got in only when it took at least as long as
the youngest task among the five had existed, and it took that task's
place. The main thread polls the tasks that live as long as a window all
the time, as a terminal's event loop, so soon after each check the five
were polls of tasks minutes or hours old, and no hang of the rest of that
second got in. A hang was sure to be kept only when it ran across a
check, as it was then the first poll after it: by that rule one in ten of
the hangs of 100 ms and two in ten of those of 200 ms, so the number in a
"Hang repeated" line could be several times too low and leaned towards
the long hangs (read from the code, not measured on a Mac). The list of
actions had two flaws: when it was full, a new action took the place of
the first longer one, and while it had room it took no action shorter
than its shortest. Both rules are in gpui, Zed's own code, and are
changed there: `add_yield_timing` and `save_action_timing` differ from
upstream since, and a merge from upstream that touches them has to keep
the change. Choosing by length lets more polls into the five at the
start of each second: with a million polls fed to the rule in a release
build on the Linux build machine, a thousand to a reset, a poll took 5.7
ns to note where it took 4.1 ns
(`profiler::tests::keeps_the_longest_polls_whatever_the_age_of_their_tasks`,
`profiler::actions::tests::a_full_list_gives_up_its_shortest_action` and
`a_list_with_room_takes_a_shorter_action`, which run with
`cargo test -p gpui --features profiler`).

A click on a row is neither a task nor an action. Zed times a task's poll
where the executor runs it (`trampoline` in
`crates/gpui_macos/src/dispatcher.rs`); the window's event callback runs
the handler of a mouse or key event itself (`handle_view_event` in
`crates/gpui_macos/src/window.rs`), a row's `on_click` calls
`open_session` there, a click dispatches no action, and a frame is drawn
from the display's callback. So the three entries above never told how
long a click or a draw held the main thread, only of the tasks a click
spawned and of the actions keys started: both Macs' logs have no "Action
hang" entry. For a day this text said the entries would tell how often a
click holds the main thread. Since 2026-11-19 the log has an entry for
them: "Main thread hang detected: input mouse_up took 180ms", and
likewise `draw of a window` and `presentation of a frame`
(`report_hanging_inputs_and_draws`). They come from gpui's journal of the
main thread, which notes every input dispatch, draw and presentation and
was read for telemetry only (`HangDetector`), and are held and counted by
kind like the places: "Hang repeated: input mouse_up, 12 more in the 60s
after its report, the longest for 300ms". One that ran inside another is
told by the outer one, so a click that draws the window before it
returns is one `input mouse_up`. A key that starts an action that hangs
is in the log twice, as the action and as `input key_down`. The kind
doesn't tell which handler ran: for a click on a row of the sidebar, the
`frame_ms` of `tab-shown` in the usage record is the time from the click
to the frame that draws the tab
(`a_click_or_a_draw_that_holds_the_main_thread_is_logged_and_counted`).

## Files

| File | Content |
|---|---|
| `~/.cache/zed-claude/marks/marks.tsv` on each SSH host other than Windows | The marks of the host's sessions and folders that every Mac shows (see "Marks on hosts"): `hidden <id>`, `pinned <id>`, `hidden-folder <path>`, `pinned-folder <path>`, `fork <id> [<original>]`, `file <id> <path>`, `seen <id> <turn>`, `used <mac> <time>`, tab-separated, one per line. |
| `~/.cache/zed-claude/stopped/<job>` on each SSH host other than Windows, and on this machine | An empty file for each background job the sidebar stopped, until a click on the session's row starts it again (`attach.sh` removes it then, also when it finds the job running). |
| `~/.cache/zed-claude/ready/` on each SSH host other than Windows, and on this machine | The session started ahead that waits for its click: `<name>` holds its job, `<name>.starting` is there while Claude Code starts it. |
| `<Zed data dir>/claude_sidebar.json` | Hidden and pinned sessions and projects (of this machine, Windows hosts, and of other hosts until they are on their host), project order, sort by recent use, the last file of each session, the tabs to reopen (each with the saved workspace of its window), the forks the sidebar started with the sessions they were forked from (until 2026-11-06 also the size of the last Claude tab measured, `tab_size` and `tab_extra_rows`, which a newer Zed ignores), the unseen marks with their kind and host (`unseen_sessions`), when Zed quit last (`left_at`), and the name this Mac's Zed goes by in the hosts' marks (`mac_id`, made the first time Zed starts; a data folder copied to another Mac takes the name with it, and the two then take each other's use for their own and both alert). An unreadable file is kept as `claude_sidebar.json.unreadable`. |
| `<Zed data dir>/claude_sidebar_remote.json` | The cache of SSH folders: host, folder, connection options without a password, and the last listed sessions; and the sessions each host ran when its list was read last. |
| The window's saved state | The sidebar's width and folded projects and machines, per window. |
| `~/.claude/project-icons/<folder>.svg` (or `.png`, `.ico`) on the project's machine | The project's icon, the folder written as Claude names its folders under `~/.claude/projects`. Delete it and restart Zed on the Macs that showed it to have it made again. `<folder>.failed` notes an answer that was no use, see [The list](#the-list). |
| `~/.cache/zed-sidebar/` on each SSH host other than Windows | The sidebar's start scripts and the environments of Zed's commands, `<label>-<the start of the SHA-256>`, only your account reads them; files nobody touched for 7 days go ([Short command lines on SSH hosts](#short-command-lines-on-ssh-hosts)). |
| `$TMPDIR/zed-claude-preview/` | `attach.sh`, `preview.sh`, laid out transcripts and pasted images. |
| `%TEMP%\zed-claude-attach.ps1` on Windows hosts | The Windows attach script. |
| `$TMPDIR/zed-uploads/` here, `$TMPDIR/zed-uploads-<uid>/` on Unix SSH hosts (only your account reads it), `%TEMP%\zed-uploads\` on Windows hosts | Images and files sent from the message box; files older than a day go when the next one arrives. |
| `%TEMP%\zed-claude-commands.json` on Windows hosts | The settings the commands request runs with. |
| Zed's database, `claude_sidebar_input_drafts` | The message box's drafts, per session. |
| `<agent dir>/extensions/zed-sidebar.ts`, `<agent dir>/zed/running/`, `<agent dir>/zed/inbox/` on each machine with pi | The pi extension, its running files and its inbox ([pi sessions](#pi-sessions)). |
| `~/.cache/zed-term/running/` on each machine; `kept/`, `status/`, `sock/`, `agent/`, `log/`, `bin/` and `tmux/` on SSH hosts | The records of the sidebar's terminals, the keepers' records, what their programs told, locks, sockets, ssh agent links and logs, the `zed-term` programs, and the tmux servers of older terminals ([Terminals](#terminals)). |
| `~/.cache/zed-pi/tmux/` on SSH hosts | pi's tmux servers and their configuration. |
| `$TMPDIR/zed-claude-preview/pi/attach.sh` | pi's start script, apart from Claude's. |
| `<Zed data dir>/claude-control.sock` | The socket of [The command line](#the-command-line), only your account may use it (mode 0600). |
| `<Zed data dir>/claude-sidebar-usage/<year>-<month>.jsonl` | [The usage record](#the-usage-record) of this machine, a file a month. |

## Terminals

A terminal is a shell the sidebar started, listed under its project like a
session: with "New Terminal" in the project's menu, and since 2026-11-13 also for Zed's
terminal panel, whose own shells are the sidebar's terminals
(`terminal_view::terminal_panel::set_shell_starter`, set in `init`): the
one `workspace::NewTerminal` asks for, and the one a panel gets that opened
without a terminal (see "New session and fork"). Before, those were plain
shells with no row, and with `terminal.starts_open` every project that
opened with an empty panel got one. The starter leaves the shell to the
panel for a project with several folders, on a Windows host, and for the
project a new window shows while it connects; in a window that has no
sidebar yet, as while Zed brings it back, it waits for the sidebar (up to
10 s). It is a third kind beside Claude and pi in the
same code (`Agent::Terminal`), with no box, no history and no fork.

* **Records.** Where its shell runs, each terminal has a record. One
  `zed-term` keeps has `~/.cache/zed-term/kept/<id>`: the shell's pid, the
  project folder, when it started, `keeper`, the keeper's pid, its program,
  how many tabs are connected, its socket. `zed-term` keeps them on this machine too since 2026-11-06 when Zed
  carries it for it (`terminal_driver::local_keeper_available`), and the
  store watches `kept/` here as it does `running/`. The others have
  `~/.cache/zed-term/running/<id>`: the shell's pid, the project folder,
  when it started, and `tmux` or `-`; on an SSH host the shell writes it as
  it starts (`attach_term.sh`), here the sidebar writes it for the tab's
  shell (`terminal::record_local`). A Zed built before 2026-11-06 reads only
  `running/`, so it doesn't see, and can't stop, the terminals `zed-term`
  keeps. `READ_SH` reads both with what runs in front of each shell (`ps -o
  tpgid`), its folder (`/proc` or `lsof`) and how many tabs show it (the
  keeper's count, or the tmux clients), and drops the records of shells
  that ended. Each host's reader runs it with pi's read, every 2
  seconds while one runs; here the store's scan runs it, at most every 2
  seconds. The sidebar watches the folder of this machine's records.
  `zed-term` keeps the Claude and pi sessions of a host with records in the
  same folder (`kept/claude-<job>`, `kept/pi-<id>`). The script drops those
  of processes that ended too, as the count of the tabs that show a session
  reads them (`remote::COUNT_ATTACHED`), and otherwise passes them over by
  their names, which are no terminal's id (since 2026-11-18). The shell
  reads a record's lines itself, and one `awk` reads a terminal's status
  file, so only what a terminal runs and where takes programs. Before, it
  ran `sed` four times and `ps` for every record and seven `sed` for a
  status file, and the Rust side then dropped the lines of the sessions:
  the devbox had 2 terminals and 18 Claude sessions there, and each read
  started 341 processes and took 0.33 s (0.34 s of CPU), every 2.5 s for
  each connected Mac; now 12 processes and 0.03 s, with the same lines for
  the terminals (`the_script_passes_over_the_sessions_zed_term_keeps`;
  measured with copies of the script that remove nothing,
  see [Tests](#tests); not run on macOS, where `lsof` still runs for each
  terminal).
* **Rows.** Terminals come first under their project, in the order they
  started, so they stay in place (`Agent::rows_first`). The title is what
  runs in front of the shell, or else where the shell is: the project's
  name in its folder ("~" for the home folder's project, as its header
  reads, since 2026-11-13), the path below it, or the full path. What runs shows
  as its program and at most two plain words after it, a subcommand or a
  script's name (`terminal::short_command`: wrappers such as `sudo` and
  `env` with their options and assignments go; a plain word has only
  letters, digits and `._+-/`, no leading `-`, at most 24 characters; a
  path shows its last part), so `curl -H "Authorization: …"` is `curl` and
  `npm run dev` stays whole; before 2026-11-06 the title was the whole
  command line, arguments with passwords or tokens included, also in `zed
  claude ls`, which Rex avoids the same way ("Rex never returns the other
  arguments, because they can hold secrets"). The line under it says
  "running in <folder>" or "idle", or what the terminal's programs tell
  (see Status). The row goes when its shell ends.
* **Status** (since 2026-11-06, terminals `zed-term` keeps). The keeper
  reads the shell's output for what its programs say about their work
  (`crates/zed_term/src/status.rs`): reports of the Program Status
  Protocol (OSC 7501, Rex's, revision 0.4: idle, working, done, blocked
  with permission, question or auth, error; records per id with the
  protocol's limits and lifetime: working and blocked go when the command
  in front ends or a prompt mark `OSC 133 ; A` comes, done and error stay
  until a key goes to the shell), notifications (OSC 9, 777 and kitty's 99,
  as done with their text), ConEmu's progress (OSC 9;4, until a report
  comes), and a command that ran 10 seconds or more and ended (done with
  its name and how long it ran, or error with the shell's exit code when it
  marks one, `OSC 133 ; D`; not one that ended within 2 s of a key, as `:q`
  in vim). It answers `OSC 7501 ; ?`, which Zed's terminal doesn't, so
  Claude Code 2.1.318 typed into a terminal reports idle, working and done
  (checked in a pty on 2026-11-06; background sessions' workers don't
  report). The bell counts for nothing: completion rings it. The most
  urgent record goes to `~/.cache/zed-term/status/<id>` (`key=value`
  lines, at most four writes a second; a folder of its own, as an older
  `READ_SH` drops files it doesn't know in `kept/`), which `READ_SH` reads
  with the record; the store maps it as pi's states: working to
  `Working`, blocked to `NeedsPermission` or `NeedsInput` with its message,
  done and error to an idle status with the job state `done` or `failed`,
  so badges, marks, Glass and Submarine and `zed claude wait
  --until needs-you` work as for sessions. A terminal finishes without
  having worked, as a command does, so a new done or failed time of a
  terminal counts as a turn that ended (`terminal_ends` in
  `track_status`). The row's second line is the program's message (with
  its progress), or "<command> finished after 12 min"; while it shows a
  command that ended, the title is that command. A terminal makes at most
  one sound or pop-up in 30 s (`TERMINAL_ALERT_GAP`). On this machine the
  store watches `status/`; an SSH host's terminals are read every 2 to 5
  seconds with the running list, so a change there shows within that.
  Terminals in tmux, and those in their tab's own shell, have no status.
* **zed-term.** On an SSH host the shell runs under `zed-term keep`, a
  program of the sidebar's own (`crates/zed_term`; before 2026-11-06 tmux
  kept it, see below). The tmux way made Zed's tab show what tmux drew
  again with its own idea of the screen, so each kind of output needed its
  own fix (the scrollback, the earlier output, output while the connection
  was away). The keeper runs the shell on a PTY of its own and feeds every
  byte of its output to a copy of the same alacritty Zed's tab runs, from
  the copy in `vendor/` that both build with, so the two read the bytes
  alike.
  * **Programs.** Zed carries `zed-term` for Linux x86_64 and aarch64
    (static, musl) and macOS arm64, in the Mac app under
    `Contents/Resources/zed-term/`; in a build beside its program under
    `zed-term/`, or in the folder `ZED_TERM_BINARIES` names.
    `script/zed-term-binaries <folder>` builds all three (the Linux ones
    linked by `rust-lld` on any machine, macOS ones only on a Mac), and the
    Mac app's bundle script runs it each time, so the app never carries an
    older `zed-term` than its Zed. Before a tab
    opens, the sidebar checks in one command (`uname -sm`) that the host
    has its program, `~/.cache/zed-term/bin/zed-term-<16 hex of its
    SHA-256>`, and sends it otherwise (on stdin; the host checks the
    SHA-256 before it uses it, and removes older programs no record names
    and nothing ran for 7 days). A host that had the program isn't asked
    again for 10 minutes (`KEEPER_CHECKED_FOR`, since 2026-11-13; before,
    every new tab ran the check first, a command over the connection each
    time); a program that went meanwhile leaves the tab without
    `zed-term`, as the attach scripts check that it runs. After those 10
    minutes the next tab takes the name the host had as well, and the host
    is asked in the background, once (`known_keeper`, since 2026-11-18).
    A check in the background that got no answer, as while the connection
    is away, keeps the name and has the next tab ask again
    (`ask_again_next_time`, since 2026-11-19; before, it forgot the name,
    and the tabs that connected again after it each waited for a question
    of their own). The tabs that open while a host is asked wait for that
    one answer (`join_check`, `running_checks`, since 2026-11-19,
    `tabs_that_open_together_ask_a_host_once`): before, each asked for
    itself, so the tabs Zed brings back when it starts each ran the check,
    and after an update of Zed, when the host doesn't have this Zed's
    `zed-term` yet, each sent the program (read from the code, not counted
    on a host).
    Before, that tab waited for the answer: by the usage records, with the
    time of the last check estimated from the opens before, that was 12 of
    the MacBook's 41 click opens of sessions outside worktrees and 11 of
    the Mac mini's 31, and the step from the terminal panel to the tab
    took 147 ms against 63 ms at the middle there, and 200 ms against 126
    ms (`a_tab_takes_the_zed_term_a_host_had`; the background check itself
    has no test, as tests carry no `zed-term`). Without a program for the host, or when
    it couldn't be sent, the shell runs in the tab and ends with it (no
    tmux since 2026-11-06).
  * **Scrollback.** A kept terminal keeps as many lines as Zed's own
    setting for terminals, `terminal.max_scroll_history_lines` (10000 by
    default, 100000 at most), which the sidebar passes when it starts one;
    a tab that opens later gets that many.
  * **Tabs.** One tab at a time shows a terminal, its owner: on a click
    the new tab becomes it (`take`), and a tab that connects by itself
    (opened from last time, or again after a dropped connection) only
    when no tab owns it, when the owner is this same tab's old connection
    (the tab's id goes in its arguments, and `again` keeps it), or when
    the owner came from an older process of this same Zed installation
    (`terminal_driver::zed_identity`: the installation's id is kept in
    Zed's data folder); otherwise it watches. The owner gets a snapshot of
    the copy first: escape sequences that make an alacritty of the same
    size the same (both screens, the scrollback, the cursors and saved
    cursors with their pending wraps, the modes, colors, tab stops and the
    title; `snapshot.rs`, checked by feeding output to one terminal,
    copying it and comparing every cell and state, also with the snapshot
    taken between any two bytes and after a resize), taken while the
    parser is between sequences (a sequence the program leaves unfinished
    for 200 ms is dropped). Then the shell's output as it comes; its size
    is the PTY's, and its Zed answers the program's queries; the keeper
    answers those no owner got. A tab that watches shows the terminal's screen
    as it changes, read only, cut to the tab's own size and drawn again at
    most four times a second (`snapshot::view`, since 2026-11-06; before,
    only a note), on its alternate screen, so its own scrollback stays,
    with "Shown in another tab or on another Mac. Press Enter to show it
    here." in reverse on its last line (until 2026-11-18 "Shown in another
    tab. Press Enter to show it here.", 49 columns long; the line of 68 is
    cut to the tab's width, and from 2026-11-18 to 2026-11-19 a tab of 49
    to 67 columns, as in a terminal panel docked at the side, lost the end
    of "Press Enter to show it here.", the one place that tells how to get
    the terminal back, so a tab narrower than the line now shows that
    sentence alone,
    `a_watching_view_too_narrow_for_its_note_says_what_to_do` in
    `zed_term`); it is titled `terminal (watching)`
    (`terminal_driver::tab_watches`). Enter, or a click on the row, takes
    the terminal over. A tab in front that watches also takes it over by
    itself as you use its window (since 2026-11-18): when the window
    turns active while someone used this machine in the last minute, and
    in the sidebar's check four times a second while the window is
    active (`TAKE_BACK_CHECK`), once the window itself got a key press, a
    click or a scroll since the tab came in front watching
    (`Window::last_input_at`; the key or click that brought it in front
    counts, up to half a second before the check, `BROUGHT_IN_FRONT`). "In front" is the active tab of a pane of the terminal panel
    while the panel shows, or of another pane, in the window's current
    project (`terminals_in_view`,
    `ClaudeSidebar::take_back_watched_tabs`, with Enter, as a click on
    the row; `watching_since`). A tab gets one such Enter in 2 s, whether
    from this check, a click on its row or its box
    (`agent_driver::send_take_back`, one record for all three, which
    also notes an Enter you typed into the tab's terminal,
    `TAKE_BACK_SETTLES`): the click on a row that brings the window
    forward also turns it active, and a second Enter, sent while the tab
    still had its watching title, would reach the session and answer
    what it asks then. For the same reason the check waits 0.3 s after
    your key or click (`TAKE_BACK_WAITS`): when the key was Enter in that
    tab, the session is on its way. A tab that still watches after its
    Enter gets the next one only for a later key or click. From 2026-11-15 to
    2026-11-18 every watching tab of the window, also in the back, took
    its session back once the machine (not the window) had a key, click
    or pointer move, so that a switch to it changed the screen once
    (before that, a session another Mac had at another size changed eight
    times in 0.6 s as you switched to it; with the tab taken back in the
    back first, once, after 32 ms; recorded at 60 frames a second on a
    test instance, a second client of the keeper at 60 by 110). That
    rule let a tab nobody looked at take a session on a guess about which
    Mac you were at: see "Several windows and Macs" for the two Macs that
    took 5 sessions from each other every 2 to 4 s. A
    tab Zed never drew is left alone, as it has no size to give, and so
    are the tabs of a Windows host and of this machine on Windows, where a
    terminal of yours can be what took the session. Only the tab the
    sidebar links to the session takes it back by itself (since
    2026-11-16): on the Mac mini two tabs of one session in one window,
    one of them not linked, took it from each other every 4 s for as long
    as the user used the Mac, each showing "Another Zed tab opened this
    session" half the time; another tab of the session takes it with Enter
    or a click on its row only. Zed bringing its
    windows forward as it quits, or a window coming forward while nobody
    used the machine for a minute, as for a `zed claude` command, takes
    nothing (`test_a_watching_tab_takes_its_session_back_as_you_use_the_window`;
    the recording: `switch_rec.py` and `other_mac.py`, and two Zeds with
    the same sessions: `two_zeds.py`, see Tests). When the
    owner's connection goes and tabs watch,
    the one that connected or took it last gets it 5 s later
    (`PASS_AFTER`, since 2026-11-06, as Rex passes a block to the next
    client in line), told by a `Showing` message so its keys go to the
    shell; when the tab that went comes again (its tab id), it gets the
    terminal back unless keys went to it from the other tab meanwhile. The
    same goes for Claude and pi kept by `zed-term`. An owner whose tab can't
    keep up (8 MB behind) gets a new snapshot once it caught up.
  * **Sizes** (since 2026-11-06, as Rex does it). A tab Zed hasn't drawn
    yet has a terminal of 0 by 0 and connects all the same: it gets the
    screen and the program's output at the terminal's size, and its size
    counts once Zed draws it. The keeper takes a size only from the owner,
    and only a known one: an owner without one, as a tab behind others after
    a restart, leaves the size as it is, and a keeper that such a tab
    starts, as after the host rebooted, starts at 80 by 24
    (`UNKNOWN_SIZE`). An owner that isn't drawn gives way to a drawn tab:
    one that connects, or a watching tab once it gets its size; and a drawn
    tab that watches gets the terminal before one that isn't when the owner
    goes. An owner whose terminal had another size than the PTY's, as one
    that wasn't drawn, gets a new snapshot when it gets its size, as the
    screen it got was laid out for another: Zed's terminal has a stand-in
    grid of 6 rows until it is drawn, so the tab shows the last 6 rows of
    the session's screen at its top until the new snapshot comes. Both
    ends send it on at once since 2026-11-19. `zed-term attach` learns of
    a new size from SIGWINCH, which the tab's terminal sends the program in
    front of it (it still reads the size every 0.1 s too), and sends the
    first size its tab has at once, as a tab gets that one when Zed draws
    it with its box in place (`Terminal::hold_size`); a later size goes
    once it stayed for 0.1 s, as while a window's edge is dragged
    (`forward_size`, `size_goes`). The keeper does the work that waits
    for a time (`on_time`: this snapshot, a watching tab's view, a
    snapshot that waits for the program to end a sequence) as soon as a
    tab's size, a tab's take-over or a new tab makes some due
    (`do_timed_work`, a wake for the wait of `read_pty`). Before, the
    size was read every 0.1 s and sent once two reads agreed, 100 to
    200 ms after the tab was drawn, and the keeper only noted that a
    snapshot was due: its loop waits for the program's output for a time
    it works out before the wait, half a second while nothing is due, so
    with a session that waits for you the snapshot came at the end of
    that wait. On a test instance a click on "+" with a session started
    ahead showed the 6 rows at the top about 50 ms after the click and the
    whole screen only 463 ms after it (the median of 10 clicks), later
    than without the session started ahead (288 ms), and 54 ms after it
    with both changes; the tab in front as Zed started with six tabs
    showed its session 1223 ms after the start, and 725 ms with them.
    `keeper_tick.py` (see Tests), which plays such a tab
    against `zed-term` alone, got the screen again a median of 341 ms and
    at most 590 ms after the tab's size with a program that prints
    nothing (12 rounds), and under 1 ms after (an older keeper with the
    new `attach`, or the other way round, as on a host whose keeper runs
    for days: 0.14 to 0.5 s and 0.17 s). A keeper that a tab without a
    size starts, as a click on a running session without a tab does when
    its `ssh` asks for the terminal before Zed drew the tab, starts
    `claude attach` at 80 by 24 as before, and the tab's size now reaches
    it before Claude has started and read it: the session got 24 rows of
    80 columns first and the tab's size 0.2 s later in 4 of 8 such clicks
    before, with its screen 0.33 s after the click, and in none of 8
    after (0.14 to 0.18 s).
    A tab that watches gets its view once it has a size.
    (`keeper::tests::a_tab_that_gets_its_size_gets_the_screen_again_at_once`,
    `attach::tests::the_first_size_goes_at_once_and_a_later_one_once_it_stayed`.)
    Before, the attach scripts waited until the tab was 10 rows tall, so a
    tab behind others connected only once you switched to it.
  * **Ending.** The keeper ends when its shell does, after its last
    output went out, and the tabs close. Stop goes through its socket
    (`zed-term stop`), see Stop. It also ends after 7 days without an
    owner when nothing runs in front of the shell.
  * **Environment.** The shell has no `ZED_TERM`, so a shell setup that
    starts tmux in Zed's terminals (as on the devbox) leaves it alone, and
    has `ZED_TERM_ID=<id>`. When the first tab came with an ssh agent, the
    shell's `SSH_AUTH_SOCK` is a link of its own (`agent/<id>`), which a
    later owner's agent replaces.
* **tmux.** Terminals started before 2026-11-06 on an SSH host with tmux 3.4 run in a tmux server, which `open` and `again` still attach to and Stop still ends; new ones never do. Such a terminal's shell runs in a tmux server
  named after the terminal under `~/.cache/zed-term/tmux`, with the same
  configuration as pi's plus `smcup@:rmcup@`, so the shell's output scrolls
  into the tab's own scrollback, and a history of 10000 lines. A tab that
  opens later, as after a restart, a closed tab or on another Mac, first
  gets that history (`capture-pane -e -J`, rewrapped to its width) and as
  many empty lines as it is tall, as tmux clears the screen as it
  attaches; a tab whose connection dropped keeps its own. The shell
  sees `TMUX`, so a shell setup that starts tmux for each terminal (as on
  the devbox) leaves it alone. The server ends after 7 days without a
  client unless something runs in front of the shell.
* **Typing.** `zed claude send <terminal> TEXT` types TEXT and Enter into
  it, as there is no box.

## pi sessions

pi (earendil-works/pi, 1.5.0 when written) is the second agent. Shared code
knows no agent: it calls the functions of `agent.rs` and `agent_driver.rs`,
or checks what they return, such as `Agent::channel()`; those two files are
the only ones that match on the agent, so adding an agent makes the compiler
list what it has to provide. Claude's branches call the code that was there
before (`attach.sh`, `remote.rs`, the box's screen reading), unchanged.

* **Finding pi.** Each host's reader looks for pi (`command -v pi`, then
  `~/.pi/agent/bin/pi`, `~/bin/pi`, `~/.local/bin/pi`) when it connects and
  every minute, and this machine is checked at start and every minute
  (`pi_driver::detect`, `watch_local`). Where pi is, the sidebar puts its
  extension in `<agent dir>/extensions/zed-sidebar.ts` (agent dir
  `PI_CODING_AGENT_DIR` or `~/.pi/agent`) when it is missing or older,
  leaving a file of that name without the version line alone. Windows hosts
  have no pi in the sidebar.
* **The extension** works only in pi's TUI mode. It keeps
  `<agent dir>/zed/running/<pid>.json` (session, file, folder, name or first
  message, state, model, thinking level, models, commands, context use, and
  the tmux server's name when the sidebar keeps it in one) and takes
  messages from `<agent dir>/zed/inbox/<pid>/`. It is set up again for each
  session pi switches to, with one poll at a time.
* **What runs.** A host's reader reads pi's running files apart from
  Claude's read (`watch_other_agents`): every 2 seconds while a pi runs, 5
  otherwise. `HostSessions` keeps each agent's read apart (`AgentRead`):
  `has_read_host`, `host_live` and `host_read_at` are Claude's as before,
  `has_read_agent` and `agent_live` take the agent; a pi read that fails
  three times in a row stops showing pi as running, Claude's keep what they
  read last. An id two agents use stays with Claude.
* **States.** working while pi works (also while it compacts), blocked while
  an extension dialog waits (it needs you, with the dialog's title), done or error when
  `agent_settled` comes, idle when stopped by Escape. These map to the
  status and job state Claude's rows use, so marks and sounds
  work the same.
* **Earlier sessions.** The local scan reads pi's session folder
  (`PI_CODING_AGENT_SESSION_DIR`, an absolute `sessionDir` in pi's settings,
  or `<agent dir>/sessions/--<folder>--/`), from where it last read. On a
  host the folder's pi sessions are listed with Claude's, only the files
  that changed coming over again. Rows show π before the title.
* **Tabs.** `attach_pi.sh` runs pi; on an SSH host under the sidebar's
  `zed-term` (since 2026-11-06; `--kind pi`, the record `kept/pi-<uuid>`,
  tabs that watch titled `pi (watching)` with the note on their last
  line, as for Claude in "The attach scripts"; `zed-term` never ends pi
  for want of a tab), else with tmux 3.4 in a tmux server named `pi-<uuid>`
  under `~/.cache/zed-pi/tmux`, with its own configuration (Claude's plus
  `extended-keys-format csi-u` on tmux 3.5). The tmux server ends after 7
  days without a client unless pi works. A tab
  shows its session while its task runs (SSH) or a program other than the
  shell runs in it (here), and not while it shows a note titled
  `pi (message)`; on an SSH host also while the host doesn't list the
  session as running (see "How a row finds its tab").
* **The message box** hands the message to the extension (`Channel::Extension`):
  the box writes it to the inbox, waits up to 2 seconds for the extension to
  take it, and puts it back with the reason when pi isn't running, doesn't
  take it, or turns it down (another session, no model). In a sidebar tab
  (`attach_pi.sh` sets `ZED_PI_BOX`) the extension takes pi's input line and
  footer out of the way (since 2026-11-05; before, they showed above the
  box, two boxes in one tab): the input line draws only while it has text,
  as when you type into the terminal, where pi takes the keys as before;
  the footer not at all (the box shows the model and context use). pi puts
  both back for each session, so the extension sets them at each
  `session_start`. `/compact`, `/model <provider/model>`, `/thinking
  <level>`, `/name <name>` and `/quit` run through pi's API; pi's other
  commands, and `/model`, `/thinking`, `/name` alone, run as if typed into
  pi's input line, so `/tree`, `/settings` or the model list show their
  pickers in its place (version 1 of the extension turned them down with
  "type /tree in pi's own input line"; the box still does that for a pi
  that started with it). The model and the context ring come from the
  running file.
* **`zed claude new --agent pi <project>`** starts one; `ls` and `rows`
  name each session's agent.

## Known gaps

Each entry says how it was found. The gaps the end to end run of 2026-10-15
found were fixed the same day; what is left:

1. **A `claude` you typed into a terminal of an SSH project is found only by
   its title.** Before its first prompt Claude titles the tab "✳ Claude
   Code", and two running sessions of one host can have the same title; then
   the click gives "Runs in another terminal on <host>", the tab doesn't
   count as looked at for pop-ups, and the close prompts don't list it.
   Found by reading the code.
2. **A tab that went on to another session keeps its link until the sidebar
   knows that session's name**, as when you open another session from
   Claude's list in that tab: until then a click on the old session focuses
   the tab, which shows the other one. Titles the sidebar doesn't know can't
   drop links, since Claude titles a tab "✳ Claude Code" at first. Found by
   reading the code.
3. **The design relies on Claude Code's behavior** (see [Terms](#terms)),
   seen with 2.1.296 to 2.1.300: its terminal titles, `/exit` detaching a
   background session, the `spare` field. Since 2026-10-23 also on its job
   files, as 2.1.309 writes them: `state`, `tempo`, `needs` with its
   placeholder "send a prompt to start", `detail` and `updatedAt`, the
   `state` that `claude agents --json` prints, and the ScheduleWakeup
   result's `toolUseResult.scheduledFor`; whether Claude on Windows writes
   job files is not checked. A new version can change them.
4. **Zed's own behavior, outside the sidebar**: a shell tab of an SSH project
   you never typed in stays open and dead after the connection drops; on
   Linux every pop-up close logs "window not found" from GPUI; `ctrl-alt-;` (`cmd-alt-;` on macOS) moves the focus back
   out of the sidebar when it is already there; opening an SSH project in a
   new window, also when Zed starts, leaves one local shell running in the
   home folder with no tab, from the empty local project Zed shows while it
   connects (its terminal panel starts a shell with `terminal.starts_open`),
   until Zed quits; a row's tooltip keeps the row it was first shown for when
   the list moves under the pointer. Found end to end on 2026-10-15. When Zed
   connects again to a host whose shared SSH connection itself is gone, it
   ends that connection (`RemoteClient::reconnect` kills the ControlMaster),
   and every terminal tab on the host, Claude tabs included, ends in every
   window, as it would anyway with the connection gone; the tabs of
   background sessions open again by themselves once Zed is connected and
   someone uses the Mac (see "SSH connection drops"). Before it does,
   Zed asks whether the connection still reaches the host (`still_answers`
   in `transport/ssh.rs`: `ssh -O check` on its ControlPath, then `exit 0`
   over it, which sh, cmd and PowerShell all run, 5 s at most; before
   2026-10-18 `true`, which a Windows host's shells lack, so the connection
   was ended there too); when it does, as when only Zed's server stopped
   answering, it keeps the connection and starts only the server's proxy
   again, so the terminals stay; the check runs over the master without
   the connection's port forwards, which the master holds already (before
   2026-10-18 a server that missed 5
   heartbeats made Zed end every terminal on the Mac to that host, seen on
   the MacBook Pro that day). A connection that another project is
   connected over, its server answering with no heartbeat missed, stays too
   (since 2026-11-18, `ConnectionPool::serves_a_connected_client` in
   `crates/remote`): the check needs the host to start a shell within 5 s,
   which a busy host fails, while a server that answers over the connection
   shows that it works. On 2026-11-18 the MacBook Pro's network changed at
   22:16:26 and its ten devbox projects connected again at 22:16:30; nine
   were connected over a new connection at 22:16:36, the tenth failed twice
   ("Timed out resyncing remote client"), and its third attempt failed the
   check and ended the connection at 22:16:53, with the nine projects and
   every tab on the host. At 22:18:38 eight projects whose attempts had
   failed ended the connection of the one that had got through at
   22:18:28, while each step of connecting took the host 4 to 5 s, and the
   projects were back only from 22:20:06. A project whose own attempts keep
   failing now tries again over the shared connection, 30 s apart at most,
   and the connection is ended only once no project is connected over it,
   which a dead one shows within 10 s as the others miss a heartbeat
   (`test_a_reconnect_keeps_a_connection_another_client_is_connected_over`
   in `crates/remote`). A project that is checking the connection itself,
   after a network change and a ping its server didn't answer, doesn't
   count as connected over it (since 2026-11-19): a project shows as
   connected until its first missed heartbeat, up to 10 s after its server
   last answered, while a network change has the connection judged within
   9 s, so that "connected" could be older than the check that had just
   failed. When a change took the connection, the checks of the projects
   on the host end within milliseconds of each other, and a project whose
   check ended while another, still checking, had missed no heartbeat yet
   kept the connection for it, connected again over it, failed after 5 s
   ("Timed out resyncing remote client") and tried again 1 s later, about
   6 s later than before 2026-11-18. The ping after the change is newer
   than the heartbeat, and a project whose ping wasn't answered is no
   proof against the check; one whose ping was answered still keeps the
   connection. Found by reading the code on 2026-11-19, in no log so far
   (`test_a_client_that_checks_the_connection_does_not_keep_it`). The rule
   holds for a project whose own check followed such a ping. A project
   that connects again for a reason of its own, as the tenth above after a
   failed attempt, has no ping to set against theirs, and its failed check
   leaves the connection to the checks that are running: each ends a
   connection that is gone within its 5 s, and one that passes shows that
   the connection works. For a day (2026-11-19) the rule counted the
   checking projects out for that project too: with nine projects checking
   after a network change that stopped the network for a few seconds, the
   tenth, whose check began before theirs and failed first, ended the
   connection that the nine checks would have passed, and every tab with
   it, as at 22:16:53 on 2026-11-18. Found by reading the code, in no log
   (`test_a_reconnect_leaves_the_connection_to_a_client_that_checks_it`).
   Over a connection that is gone, that project's attempt fails after 5 s
   and the next one, 1 s later, finds it ended by the others. Why the
   tenth project's first attempt failed after 5 s is not found. A
   ControlMaster you started yourself, which
   Zed uses when `ssh -G` names one for the host, is never ended by Zed:
   when it no longer reaches the host, Zed's next connection makes a master
   of its own rather than use it again, as `ssh -O check` still passes
   while its network is gone and the connection over it would hang; a later
   connection uses it again once `exit 0` over it answers, which the lookup
   gives 5 s at most (`DoubtedMaster`, `find_existing_control_master`;
   before 2026-10-19 the reconnect used it again and could hang until ssh
   gave up). Terminals that ran over such a master stay until it exits, as
   Zed doesn't end a master of yours on a check that a slow network can
   fail; neither Mac's ssh config gives devbox one (`ssh -G devbox`:
   controlmaster false). On Windows, which has
   no ControlMaster, it still ends the connection. A click on the title bar's empty space
   takes the keys from the box, and what you type then goes nowhere (found
   on the MacBook Pro on 2026-10-18).
5. **A "Starting proxy…" dialog can stay up without connecting** when the
   sidebar opens an SSH folder over a host connection, seen once after
   switching projects with the title bar's picker; Cancel and a second click
   work. The cause is not found; the dialog and the connection are Zed's.
   While such a dialog shows, the sidebar's opens of other hosts wait 2
   minutes and fail, and Zed's own opens fail at once, as its connection
   still runs. Found end to end on 2026-10-15.
6. **On an SSH host a fork's last prompt can still be its original's** until
   its second message, when the end of its transcript that is read holds no
   message you typed. Found by reading the code.
7. **Tabs from last time come back after the panel's other tabs**, such as
   the shell Zed restores itself, wherever they were among them. Among
   themselves they keep their order (fixed 2026-10-17: they reopen at the
   same time, and each took its place when its terminal was ready, after
   the tab in front, which moved the tab that had the keys ahead of the
   others), and so do the tabs of a project that left the window, as after
   a Reconnect (fixed 2026-10-18, see "Closing a tab"). Found end to end on
   2026-10-15.
8. **Not tested.** Windows SSH hosts (`attach.ps1`; prompt search skips
   them), and macOS only code (the `afplay` sounds, the macOS pid start
   check, image paste and the clipboard copy in the preview). The unit tests
   don't cover local clicks, Stop, stopping when a tab closes,
   pop-ups, or the restore of the terminal panel.
9. **The message box relies on Claude Code's screen**: the rules, `❯` and
    the footer words of 2.1.301; the lists, panels, transcript view,
    spinner rows and background agent rows were checked again with
    2.1.309 and both renderers on 2026-10-23 (permission prompts, MCP
    elicitation and "Run a dynamic workflow?" weren't captured, and "N MCP
    tasks still running" couldn't be made there). A new version can change them; the box
    then hides nothing and sends nothing: after at most 10 s the message
    comes back into the box. On Windows the paste
    through ConPTY is not tested; the commands request's PowerShell script
    was run by hand on a Windows 11 PC (Windows PowerShell 5.1). On an SSH host the model label, the context, the last turn and
    the history come from the last 64 KB of the transcript, which Claude
    Code 2.1.301 fills with request records. The model and the context stay
    what an earlier read found (`keep_earlier_reply`); the last turn shows
    only when its first message is in those 64 KB (in 8 of 40 transcripts
    of a day on the devbox, 2026-10-17), and the history is often missing.
    A Windows host's end of a transcript keeps the large records.
    The context and the last turn rely on records of Claude Code 2.1.302
    (`api-request` with its betas, `stop_reason`, `turn_duration`); without
    them the ring and the tooltip's line leave out what they can't tell. Command aliases (such
    as `/review`) are not in the menu, though Claude takes them. Drafts are
    not capped. After Claude resumes a session with `--resume` (a
    conversation whose job is gone, or one opened in a tab after `/clear`
    took its job id) the model label shows the transcript's last model until
    the next answer, though such a session runs the default model, when
    the banner can't be read: a narrow tab cut or wrapped the name, or the
    banner is above the last 200 rows. A stopped background session keeps
    its model, as Claude Code starts its job again with it.
    Found while building it and using it on the MacBook on 2026-10-16.
10. **A transcript watch that stops sending while its hidden folder stays in
    the project goes unnoticed.** Which sessions run is still read every
    5 seconds, but "what it is doing" and the titles from transcripts stay
    as they were until the next change event or a new reader. Why Zed's
    server dropped the registry folder of one devbox project on 2026-10-16
    (the case the folder check now repairs) is not proven; the likely cause
    is the `AddWorktree` and `UpdateProject` race described in
    `handle_add_worktree` of `headless_project.rs`. Found while looking
    into Stop failures on 2026-10-16.
11. **Saved workspaces of windows that didn't come back stay.** The row of
    a window that failed to come back after a restart keeps its old
    session id, and `own_remote_workspace`, or
    `new_local_with_saved_workspace` for a local folder whose first saved
    workspace another window shows, tries it before the rows of closed
    windows (`session_id IS NULL` comes last), so a new window of that
    folder can get it; a save deletes it only once it has no session or
    from its own window. Deleting rows of older sessions on any save
    (2026-10-19 for a while) deleted rows a window not yet back keeps for a
    project group, so they stay. Of those rows, a later open of the folder
    takes the newest (`session_id IS NULL` last, then the newest save),
    which is the last layout of a window that didn't come back; older ones
    stay. Found by reading the code on 2026-10-18.
12. **Some records of the sidebar only grow**: `reopen_order` and
    `reopened_order` keep an entry per session or terminal until the window
    closes, and `SharedState::stopped` one per stopped session,
    `clicked_workspaces` and `viewed_here` one per project or session, for
    the run. `front_at_quit` is cleared once no tab from last time is still
    opening, and `tab_ranks`, `tabs_in_front` and `tabs_with_keys` drop the
    records of terminals that went at each save of the shown tabs (since
    2026-10-18). They stay small. Found by reading the code on 2026-10-18.
13. **A tab whose script ran `open <id>` before a Stop ended can start the
    session again.** A Stop while a tab of the session is still opening
    ends that open (see the Stop rows); a tab whose script already ran
    `open <id>` before the stop ended can still have started the session
    again. Found by reading the code on 2026-10-18.
14. **Copilot's server sometimes drops the newline a list suggestion starts
    with** ("three1. First item"); Zed shows its text as it comes. Seen in
    the server's replies on 2026-10-18.
15. **The first restart after an update from a build before 2026-10-18
    gives a shared saved workspace to one window.** Two windows of one SSH
    folder shared one saved workspace then; the first restart gives that
    row to the window that comes back first, and the other gets a new saved
    workspace with no editor tabs (its Claude tabs come back, as the
    sidebar saves them, its editors don't). From then on each window keeps
    its own. Found while fixing the review of 2026-10-18.
16. **A longer path you type by hand counts as a mention of a shorter file
    it starts with.** A file's mention counts wherever it stands, unless it
    is the start of the longer mention of another file in the box (see
    "Images and files"); a longer path you type by hand, with no file of
    its own in the box, counts as a mention of a shorter file in the box
    that it starts with. Found while fixing the review of 2026-10-18.
17. **Closed on 2026-11-21** (a message sent from another window or Mac,
    put back after a stop here, went with the next message): what Claude's
    input row holds comes into the box or its history, and a message
    clears the row before it goes (see "Text in Claude's input row that
    the box didn't just paste" under "Sending"). Found in the review of
    2026-10-19.
18. **An input method composition open when you send with the mouse can still
    change the message.** The box stops new compositions while a message
    waits for its image, but one already open goes on until committed.
    Found in the review of 2026-10-19.
19. **With `session.restore_unsaved_buffers` off, a project kept for its unsaved
    changes next to the one that replaced it goes on reconnecting with the
    server name of the saved workspace it gave up.** The new project's
    server has that name, so the two can take the server from each other.
    Stopping the old project's reconnects needs a change in the remote
    client. With the default setting the old project goes. Found in the
    review of 2026-10-19.

20. **A new background session whose tab never named its job links by when
    it started.** Zed takes a terminal's output in batches a few
    milliseconds apart and keeps the last title of a batch; when the attach
    script's `claude <job id>` comes together with Claude's own title, as on
    a connection that stalled for a moment, the tab waits `JOB_TITLE_WAIT`
    (10 s) and then takes the first new background session in its folder
    whose job no tab named, as every tab did before 2026-10-23. Found while
    building it on 2026-10-23.
21. **A watching tab without `zed-term` doesn't follow its session.** On a
    host without the sidebar's `zed-term`, and on this machine without it,
    as on an Intel Mac, it shows its one line until Enter, not what the
    session does (with `zed-term`, since 2026-11-06, it shows the session
    live, see "The attach scripts"; until 2026-11-18 this entry said so
    for every watching tab); a session that ended meanwhile
    starts again on Enter there, as a click on its row would. Tabs of a Zed
    built before 2026-10-23, as on a Mac not updated yet, run `claude attach`
    as their script itself, which a newer tab doesn't recognize as a Zed
    tab: neither takes the session from the other, and the size claims
    decide as before. Found while building it on 2026-10-23.
22. **Two Macs that need the same project icon at the same time both ask
    Claude.** The host checks for a saved icon only before Claude starts,
    so both draw one; the file the last one saved stays (an SVG over a PNG
    or ICO), and the other Mac shows its own until Zed restarts. Two
    folders whose paths differ only in characters other than letters and
    digits (`my_app`, `my-app`) share one icon file. Windows
    hosts get no icons yet. Found while building the icons on 2026-11-02.
23. **Ctrl+Z and Claude's list of sessions act on every tab of a session
    kept by `zed-term` or tmux.** Its tabs share one `claude attach`: Ctrl+Z in one detaches
    it and closes the session's tabs on every Mac, and `/exit` followed by
    picking another session in Claude's list moves all of them to that
    session, while the tmux server or the keeper keeps the first job's
    name. Found in the review of 2026-11-04.
24. **A Zed built before 2026-11-05 on another Mac doesn't know the tmux
    kept sessions.** Its tab runs its own `claude attach` next to the one in
    tmux, so the session takes the size of whichever attached or changed
    size last, as before, and its `take` doesn't end the one in tmux (its
    parent isn't the attach script). Once both Macs run the new build, all
    tabs share the server. The same goes for a Zed built before 2026-11-06
    next to the sessions `zed-term` keeps: its tab runs its own `claude
    attach` (`COUNT_ATTACHED` counts it), and Ctrl+Z there ends only its
    own.
25. **Claude's color scheme reports don't reach it through tmux.** tmux
    3.4 doesn't pass mode 2031 on, so Claude in a tmux kept session doesn't
    hear when the Mac switches between light and dark. Found in the review
    of 2026-11-04.
26. **Outside macOS, a tab can wait up to 30 s after the network comes back
    without a sleep.** The tab's `ssh` starts again once Zed is connected,
    and Zed's reconnect tries again on its own schedule (`reconnect_delay`:
    1, 2, 4, 8, 16, then 30 s apart), which a wake from sleep cuts short
    (`retry_now`). On a Mac, since 2026-11-05, Zed also hears when the
    network changed and is usable (`NWPathMonitor`, Apple's advice for
    retrying after a failure; gpui's `on_network_change`): 1 s later
    (`NETWORK_CHANGE_SETTLE`, as changes come in bursts) a wait between
    attempts ends, and a connection that looks connected but doesn't answer
    a ping within 3 s (`NETWORK_CHANGE_PING_TIMEOUT`) connects again at
    once, rather than after 5 missed heartbeats, about 50 s
    (`test_a_network_change_reconnects_a_connection_that_stopped_answering`
    in `crates/remote_server`). Since 2026-11-18 it connects again only when
    the connection no longer reaches the host either (`still_answers`, asked
    before the server's proxy is touched, and not a second time by the
    reconnect): on that day the MacBook Pro connected again 38 times so and
    the Mac mini 9 times, after a network that stood still for 8 to 13 s,
    found the connection answering and started only the proxies again,
    which showed every project as connecting for a moment and failed what
    the sidebar was reading ("no remote connection"). A server that stopped
    answering over a connection that works is left to the heartbeat, as
    without a network change
    (`test_a_network_change_keeps_a_connection_that_still_answers` in
    `crates/remote`). A later change starts the wait and the ping over, and
    leaves a check of the connection that has begun to finish
    (`check_connection`, a task of its own since 2026-11-19), so a
    connection that is gone is ended at most 9 s after the change whose
    ping wasn't answered (1 s, 3 s for the ping, 5 s for the check), as
    before 2026-11-18, when the reconnect made the check. For a day the
    check started over with the rest, so a change during its 5 s, which a
    connection made over another Wi-Fi takes in full, put the end of the
    connection off by 5 s or more, and changes that kept coming less than
    9 s apart left it to the heartbeat, about 50 s; the projects showed as
    connected and the tabs waited meanwhile. In the MacBook Pro's log of
    2026-11-18 a change came 1 to 3 s after a ping wasn't answered three
    times (12:53:58, 17:05:06, 17:14:09), and two changes one after the
    other were 4 to 9 s apart 105 times on the two Macs
    (`test_a_network_change_during_the_check_leaves_it_to_finish`). Linux
    and Windows report no such change. In
    the e2e on a Linux test instance on 2026-11-05, after the host's port
    was blocked for 40 s, the tab's `ssh` started again 17 s after the port
    opened; blocking a port changes no network, so that case stays the same
    on a Mac too. Measured on the MacBook Pro the same day with Wi-Fi off
    for 10 s: Zed reconnected 4 s after Wi-Fi went off, ssh got through 1 s
    after it came back, then the devbox's server took the new connection
    only 4 s later, once the host noticed the old one was gone, and the tabs
    started again at the next 2 s check, 7 s in all. Since then a proxy that
    connects again ends the proxies of its identifier first
    (`end_previous_proxies` in `crates/remote_server`, on the hosts that run
    the fork's server), and the tabs start again when the connection
    changes.
27. **`zed claude` doesn't work with a Zed on Windows, and a Claude session
    can't name its own tab.** The socket is a Unix socket (a Windows Zed
    would need a named pipe), and a command names a session by its id,
    as nothing in a tab's terminal tells which tab and Mac it is.
28. **`zed claude new`, `fork` and `open` get nowhere in a window that isn't
    drawn, where `zed-term` doesn't keep the session.** A window behind
    another, or on another Space, draws no frames, and a new tab has no size
    until it is drawn. Where `zed-term` keeps the session (SSH hosts and
    this machine, since 2026-11-06 in the afternoon) the session starts all
    the same at the size it had, or 80 by 24. Elsewhere the attach script
    waits for the size: `new` and `fork` give up after 15 s on a tab Zed
    hasn't drawn (`Terminal::drawn_size`; before 2026-11-06 a tab under 10
    rows) and say so: its window covered, minimized or off screen, or the
    screen locked or asleep (since 2026-11-06; before, they waited 90 s and
    said only that nothing showed, which three testers on the MacBook Air's
    locked screen ran into); bring the window to the front.
    A test Zed there needs `ZED_STATELESS=1` (macOS's single-instance check
    ignores `--user-data-dir` and hands the open to the running Zed), the
    user's settings (a new data folder's default `auto_update` replaced the
    test copy with the official 1.27.0, and its folders aren't trusted), a
    folder Claude Code trusts, and its window on top.

29. **pi: two windows or Macs opening the same stopped pi session at once
    can start two pi**, and pi itself lets two terminals open one session.
    Found in the design review of 2026-11-05.
30. **pi: a working pi whose last tab closed keeps running after its turn**;
    its row shows it running until you stop it. Design decision of
    2026-11-05.
31. **pi without `zed-term` or a tmux server (a Mac Zed carries no
    `zed-term` for, or a host without either) ends with Zed or the
    connection**, and a second tab of it only shows "This
    session is running in another terminal". Design decision of
    2026-11-05.
32. **pi: the box doesn't know whether pi took a message once it went**; a
    later error shows in pi's own screen, and the message is in the box's
    history. pi needs you only for extension dialogs. Found in
    the design review of 2026-11-05.
33. **pi: a `--session-id` you chose yourself in two folders, a project's
    own `sessionDir` and a `PI_CODING_AGENT_DIR` set only for interactive
    shells** aren't followed. tmux 3.6 shows stray text in pi's editor at
    start (pi's tmux.md). Found in the design review of 2026-11-05.
34. **pi in a sidebar tab shows no footer**: the folder, git branch, token
    and cost counts and extension statuses (`setStatus`) are not on screen;
    `/session` shows the counts. Text typed into the terminal goes to pi's
    own input line, which shows while it has text, rather than into the
    box: pi can't tell Zed in time whether its input line or a picker takes
    the keys. Design decision of 2026-11-05.

35. **Terminals: a tab that opens later, or again after a dropped
    connection, gets the keeper's scrollback**, as many lines as
    `terminal.max_scroll_history_lines` (10000 by default; a
    tab's own keeps 100000), in place of what it had. A terminal on a
    machine Zed carries no `zed-term` for (an Intel Mac) ends with its tab
    and with Zed. `zed claude stop` of a terminal that runs a command
    waits for the question in the window, as for a Claude session at work.
    Design decision of 2026-11-05. Until 2026-11-13 the terminals of the
    terminal panel's "+" weren't listed; still not listed are the plain
    shells Zed starts another way: a split of the terminal panel, "Open in
    Terminal" (`workspace::OpenTerminal`), a terminal in the center pane,
    a shell on this machine in an SSH project, and the shells that were
    open before the build of 2026-11-13, which Zed brings back as they
    were until you close them. A `claude` typed into a terminal the
    sidebar keeps on this machine is listed, but a click on its row doesn't
    find the tab, as the tab's own process is `zed-term` (the terminal's
    row does); on an SSH host it is found by its title as before.
36. **Terminals: what a snapshot of `zed-term` doesn't carry.** A cell a
    tab moved over shows a space, as a tab in a snapshot (it holds a tab
    character in alacritty, which copying gives as a tab). The title stack,
    and in the alternate screen after a resize a primary saved cursor away
    from the primary cursor. A pending wrap away from the last column (only
    after a backward tab or a resize of the alternate screen, until the
    cursor moves). In origin mode a cursor outside the scrolling region
    away from the saved cursor. A sequence the program leaves unfinished
    for 200 ms while a tab connects is dropped in both. Output on its way
    while the owner resizes goes into the keeper at the old width, so the
    next snapshot gives the keeper's version of those lines. Answers from
    the old owner's Zed to queries it got before a takeover are dropped.
    A Zed built before 2026-11-06 doesn't see the terminals `zed-term`
    keeps. Found writing and reviewing it on 2026-11-06.
37. **Terminals: status comes only from what programs say and from
    commands that end.** A program that sends none of these sequences and
    waits for input (a prompt that reads a password, say) shows nothing.
    A long interactive program you leave without a key (an `ssh` session
    whose host closed it while you were away) counts as a command that
    finished. A keeper started before 2026-11-06 writes no status and
    doesn't hand its terminal over, until the terminal ends. Two tabs
    taking turns faster than 5 s can hand a terminal back and forth with a
    resize each time. Design decisions of 2026-11-06.

38. **A host whose sshd allows 10 sessions per connection (the default
    `MaxSessions`) slows down once a window has about 9 projects and tabs
    on it, and the devbox, which allows 64, past about 58.** Every
    project's server, every tab, the reader's adapter and every command of
    the sidebar is a session of the one connection
    Zed keeps to the host; sshd refuses the one past its limit ("Session open refused
    by peer"), and `ssh` then opens a connection of its own for it, about
    200 ms on loopback and more over a network (41 ms of CPU on this
    machine against 2.3 ms, and 31 to 35 ms and 50 processes on the host),
    with a prompt where the
    host asks for a password. The sidebar's reads of the host then take
    that much longer each. Found on a test instance
    on 2026-11-12, where the registry script took 217 ms in place of 25 ms.
    Since 2026-11-19 a Zed holds one session for each project open on the
    host, in every window, one for each tab there, and one adapter (see
    "One list at a time" in [SSH hosts](#ssh-hosts)), and the sidebar's
    commands add up to about 5 for a moment: 15 projects and 20 tabs hold
    36, and 51 when a second window has the same 15 projects. Each Mac has
    a connection of its own, so the count is per Mac. One server for each
    project of each window is how Zed connects, and a tab is an `ssh`; past
    the limit the reads still work, each over a connection of its own. A
    test window with 45 projects and 21 tabs is past 64 with these alone,
    and its shared connection twice stopped answering for about 45 s
    (2026-11-18, 22 projects connected again together); why is not found,
    it was not seen within the limit, and that size was not run again
    with the lists one at a time.

39. **A message from the box of a tab that watches sometimes stays in the
    box after the tab took the session back.** With one session in two
    windows, after the other window's tab took the session back with
    Enter, a message sent from this window's box stays in the box under
    "Waiting for Claude…": the tab shows Claude's screen laid out for a
    row more than the tab has (48 rows in a tab that has 47 while the
    message waits in the box), so the box doesn't find Claude's input row.
    The keeper did hand the terminal over: its log has "tab … shows it"
    for this tab at the second of the send. So the session kept the size
    the tab had before the waiting message took a row, and the 47 rows
    never reached it, or no new screen came after them. `takeover_remote`
    failed that way in 3 of 150 runs with six test windows at once on the
    build from before 2026-11-12 and in 7 of 178 on the builds of
    2026-11-13, so it is older than that night's changes. Not looked into
    further: the next step is to log, in `zed-term`, each size its client
    reports and each resize of the keeper around the hand-over (the client
    reports a size once it stayed for 100 ms, and the box claims the
    session's size with a row less for 400 ms). The scenario keeps the
    window's picture, Zed's log and the keeper's log of each failure under
    `~/e2e-sb/results/takeover-fail-*`. Since 2026-11-18 a waiting
    message takes no row from the terminal (see "Claude's input row"), so
    the tab keeps the rows it had while the message waits; whether the
    failure still happens hasn't been measured since: run
    `takeover_remote` again.

40. **A session started ahead: what it doesn't cover (2026-11-13).** A new
    session on a Windows host, in a folder whose project
    this window doesn't have open, or started with the key
    (`claude_sidebar::NewSession`, where no pointer rests first) starts at
    the click as before. Until 2026-11-19 so did one on this machine,
    which has its session started ahead since, with the same limits: what
    follows holds there too, and this Mac's own `claude agents` shows the
    waiting session as another Mac's sidebar does. Not run on a Mac:
    `ready.sh` finds no `setsid` there and starts the keeper without a
    session of its own, which on this machine no connection's end takes
    with it; whether the keeper a click finds there is the one the tab
    then shows wasn't seen, and neither was how long a click takes on a
    Mac now (`input-row-shown` in the usage record tells). A click sooner than about 0.3 s after the pointer
    came to rest gains only the time it rested. While a session started
    ahead waits (up to 60 s, when no click follows), another Mac's sidebar,
    `claude agents` and Claude's own list of agents show it as an idle
    "New session": only the Zed that started it leaves it out. When the
    command that starts it reaches the host after the click's tab script
    (the first rest on a host after Zed started also looks for `zed-term`
    there first), the tab starts its own session and the other one ends
    at its limit. A host that restarts within the limit starts the kept
    session again without the limit; the next session started ahead on the
    host ends it. Whether to keep one ready all the time for the project in
    front, which would cover the key and the quick click at the price of an
    idle session (0.7 GB on the devbox, measured), is left to what the
    usage record shows of real clicks (`ready-session` with `age_ms`,
    `input-row-shown`).

41. **A session kept on this machine sometimes is two rows smaller after
    Zed starts again.** `back_tab_connects_local` in `size_scenarios.py`
    failed with "session … changed size at the start: (48, 52) -> (46, 52)"
    in 1 of 6 runs with the build that starts sessions ahead and in 2 of 6
    with the one before it (2026-11-13, one test instance, the runs one
    after another), so it is older than that change; the SSH twin of the scenario passed
    each time. Not looked into.
42. **Taking sessions back as you use a window: what it leaves (2026-11-18).**
    A session has one size, so the tab that takes it draws it again for
    its size: a switch to a session last shown on another Mac changes the
    screen at the click, as before 2026-11-15, without the row less and
    back the box added then. A tab in front on the Mac you come back to
    shows the watching note until your first key, click or scroll in that
    window, then takes its session about half a second later. With
    the same session in front on two Macs, it shows in the window you
    last pressed a key or clicked in, and the other one shows the note.
    Moving the pointer over a window takes nothing.
    Two windows of one Zed whose sidebars both link the same session
    follow the same rule. Two tabs of a session in one window don't take
    it from each other, as one sidebar links a session to one tab
    (2026-11-16). A Zed older than 2026-11-18 on the other Mac still takes
    every session back as its Mac counts input. On a Windows host nothing
    is taken back.
43. **Tabs from last time start no session: what it leaves (2026-11-16).**
    When Zed is not running while the host reboots, and starts more than
    an hour later, the sessions its tabs showed no longer run (the boot
    script starts them, and Claude Code lets a session go after an hour
    without a terminal), so their tabs don't come back; the sessions are
    in the list.
    A saved tab of a session on this machine that no longer runs still
    comes back as a preview with its project during the first run of Zed
    after the quit that saved it. `attach.ps1` with `reopen` was run by
    hand on the Windows PC (it ends with 0 and starts no Claude), not
    through a tab of Zed.
44. **Stop leaves a file for its job: what it doesn't cover (2026-11-17).**
    A session stopped with `claude stop` typed by hand, or from Claude's
    own list, has no file: when its turn was done, the tab of another Mac
    whose connection comes back starts it again, as before. A Windows
    host gets no file either (`attach.ps1` goes by `Get-StoppedJob`). A
    Zed built before 2026-11-17 doesn't look for the file. When many tabs
    start their `ssh` again at once, as when a Mac wakes with a dozen
    tabs, each script asks `claude agents`, and the host can take over a
    minute to answer anything else; a Stop in that minute failed ("no
    answer from devbox in time", 2026-11-16 22:55, 12 tabs). The script
    asks `claude agents` only for a session that no longer runs, as those
    12 didn't; the tab of one that runs under `zed-term` finds it in the
    registry files and joins its keeper, and starts no Claude. In the
    MacBook Pro's log from 2026-11-17 23:05 to 2026-11-18 22:35, tabs
    started their `ssh` again within seconds of Zed connecting 16 times,
    15 to 20 `ssh` for the tabs of 12 to 15 sessions in 14 of them (9 and
    5 in the two after 22:16): reads of the host took over 60 s after two
    of them (18:32:28 with 19 `ssh` for 14 sessions, 20:24 with 20 for
    15), the folders' lists came late after five, and nothing was late
    after nine, five of them with 19 or 20 `ssh` as well; of the 64 times
    Zed connected again with no tab to start, the lists came late after
    17. The log of that day has more lines "starts the ssh of" than that,
    32 at 18:32:28 and 30 at 20:24, as it wrote the line before anything
    ran: 13 and 10 of them were tries that started no `ssh` (see "Tabs on
    the host" in "SSH connection drops"). What loaded the host those two
    times is not found, so the tabs still start together, as soon as Zed
    is connected.
45. **The adapter's folder shared through locks: what it leaves
    (2026-11-18).** A server of a Zed built before 2026-11-18 takes no
    lock and sees none: it still removes versions other servers hold and
    downloads beside them, so the downloads end only once both Macs run a
    newer build and their old servers on the host are gone (a server
    without a connection ends after a day). While one server downloads a
    version, the adapter of every other project on the host waits for it,
    also one that wants a version that is there; a list that waits longer
    than 30 seconds fails once and is tried again. An agent the registry
    gives as an npm package is installed with `npm install` by every
    server on its own, without the lock (the devbox's server logs from
    before the adapter came as a binary have 139 failed runs of `npm
    install`). The locks were run on Linux only, in the unit tests; no
    Mac, no Windows host and no real SSH host has run them yet.
46. **What the usage record and Zed's hang entries still leave out
    (2026-11-18).** Since 2026-11-19 Zed keeps the five longest polls of
    each thread and the five longest actions of a second for the check
    (see "The usage record"), so the hangs of tasks and actions counted
    in Zed's log leave out those of a thread beyond its five longest of
    one second, which takes more than 600 ms of hangs in that second.
    Until then the five polls were chosen by the age of their tasks, and
    of the hangs of 100 to 200 ms likely a small part was counted. The
    two rules ran in gpui's unit tests only: no Zed with them has run on
    a Mac yet, so the numbers of a Mac's log were not compared with those
    of before. `logging::tests` fill the five themselves. The hangs
    of input
    dispatches and draws don't come from the five: gpui's journal notes
    each one, and tells in its incidents when it lost events
    (`dropped_events`), which the log doesn't show. Those entries were
    not seen in a run of Zed yet. The counts of the last minute before
    Zed quits aren't written. In the usage record, a click on the row of
    a session that
    runs in a terminal tab the sidebar didn't link (one where you typed
    `claude`) leaves no `tab-shown`, and neither does a click on the tab
    itself. `take-back-first-output` tells when the screen the keeper
    had of the session was in the tab, not when the session had drawn it
    again for the tab's size. Without `zed-term`, as on an Intel Mac or a
    host that has none, it tells when the script went on after the Enter
    and wrote its title, which is before `claude attach` draws.
    The steps `shell`, `shell-ready` and `command` of a tab on this
    machine were not seen in a run of Zed yet.
47. **The saved lists are written by the main thread (2026-11-18).**
    `claude_sidebar.json` is written within 2 s of each switch of
    sessions and with each change of an unseen mark, and
    `claude_sidebar_remote.json` when the list of an SSH folder changed,
    about once a minute for each open folder with a session at work
    (`SavedLists::save`, `RemoteCache::save`: the main thread makes the
    text, writes a new file and moves it into place). Measured on a Linux
    build machine with the same steps, 200 times each: 0.3 ms for a file
    of 43 KB (5 folders with 10 sessions each), 1.9 ms for 640 KB (25
    folders with 30 each, under 4 ms the slowest), 2.5 ms for 1.7 MB (25
    with 80 each), 14.5 ms for 8.5 MB. The SSH folders the two Macs had
    open in two weeks hold about 350 sessions on the devbox, which makes
    a file of about 400 KB and a write of 1 to 2 ms, less than a frame.
    The files' sizes on the Macs were not looked at. Left as it is: a
    thread of its own for these writes would have to be waited for when
    Zed quits, where the tabs to reopen are saved. Worth doing if
    `claude_sidebar_remote.json` on a Mac is larger than about 2 MB.

48. **Alerts on the Mac you are not at: what is left (2026-11-18,
    2026-11-19).** A Mac learns that you saw a turn from the Mac you looked
    at the session on, and since 2026-11-19 that you are at another Mac
    from that Mac's word that its Zed is in use (see "Status changes,
    pop-ups and sounds"). Of the Mac mini's 437 alerts for sessions on the
    devbox from 2026-11-13 to 2026-11-18, 94 were for a turn looked at on
    the MacBook Pro, which the wait takes away; 115 rang on both Macs
    within 4 seconds while only the MacBook Pro had been used in the 3
    minutes before, and 22 while both had been, which the Mac used last
    now gets alone. The rule was not run against that record. What stays:
    Only Zed's own windows count as use. While you work in another app for
    more than 3 minutes, no Zed is in use and both Macs alert. A window
    you bring forward and read without a key is no use either: after you
    go from the Mac mini's Zed to the MacBook Pro's, the alerts come on
    the Mac mini alone until the first key, click or scroll on the MacBook
    Pro, for up to 3 minutes (the session in front there still counts as
    looked at, see "Who looks at a window" below).
    The keys and clicks a test sends to a Mac's Zed count as use like
    yours (2026-11-19): a window can't tell them from a person's
    (`Window::last_input_time`). A GUI test of the installed Zed on the
    Mac you are not at, whose keys and clicks `zedctl` posts as system
    events, has that Mac tell the devbox once a minute that it is in use.
    While the test runs, and for 3 minutes after its last key or click,
    the Mac you are at leaves the alerts of the devbox's sessions to the
    Mac under test whenever its own Zed got its last key earlier, as
    while you read or work in another app: the sound and the pop-up come
    on the Mac under test, and on yours only once 3 minutes passed since
    the test's last key or click with the turn seen on neither. Before
    2026-11-19 both Macs alerted. The code has nothing for this: a test
    would need a way to say that its Zed doesn't count as used, which
    there is none of. `zed claude` commands go through the control socket
    and are no input to a window. Found by reading the code; not tried
    on a Mac.
    A Mac tells a host at most once a minute. When you go to the other
    Mac's Zed and come back within that minute, the Mac you came back to
    alerts, and the other one does too until this one's next word, as it
    still has this one's use from before its own.
    A Mac tells only the hosts it has a project open on. A session on a
    host only the other Mac has open alerts there, whichever Mac you are
    at, as before.
    The times are each Mac's own clock: a Mac whose clock is ahead counts
    as used later by that much, and one more than 3 minutes behind never
    counts as in use. The Macs set their clocks from the network; how far
    apart the Mac mini's and the MacBook Pro's are was not measured.
    A turn that ends in the 2 seconds before or after your first key at a
    Mac nobody used can still alert on both: the Mac tells the host within
    2 seconds of that key, and the other one's alert waits 2 seconds.
    A Mac that wakes still alerts for the turns that ended while it slept
    (35 on the MacBook Pro in those six days, the oldest for a change 15
    minutes before), unless you saw them on the other Mac meanwhile, or
    are at it, and the host's marks come within the 2 seconds, which they
    do when the host's server tells of the change, and not when only the
    read every 30 seconds brings them. A key from before the sleep counts
    with the time of day it was pressed at (2026-11-19), which was not
    tried on a Mac that slept: the unit test moves the test's time of day
    alone. The 3 minutes a window counts as looked at (`user_is_away`)
    go by the time of day as well (2026-11-19): by the executor's clock a
    Mac that woke by itself hours after its last key took the session in
    front for looked at, made no sound and told the host the turn was
    seen. When the host's
    word takes longer than 2 seconds, the sound comes and the mark and the
    pop-up go right after, as before; the usage record's `seen-elsewhere`
    tells how often. The window that held an alert and closes within those
    2 seconds gives none; the mark stays.
    An alert left to another Mac comes on this one when 3 minutes passed
    since that Mac's last use and no Mac saw the turn (2026-11-19), so
    that a Mac that went to sleep, quit Zed or lost the host leaves no
    turn without one. A Mac can't tell those from a Mac you still sit at
    without a key in Zed: after a turn that ends while you are at the
    MacBook Pro, which alerts, the Mac mini alerts too once you gave the
    MacBook Pro's Zed no key, click or scroll for 3 minutes and looked at
    the session on neither, up to 3 minutes after the turn's end or, when
    you went on using Zed, later; several turns left that way come at the
    same moment. The usage record's `alert-taken-back` tells how often,
    and whether the other Mac had alerted. Telling the two apart needs
    the Mac that alerts to say so on the host, one more write for each
    alert, which nothing does. The alert a Mac left is held by its window:
    when that window closes or Zed quits before the other Mac's 3 minutes
    are over, it doesn't come; the mark stays. This Mac leaves an alert
    longer by as much as the other Mac's clock is ahead of its own. Not tried on two
    Macs, and `two_zeds_alerts.py` was not run with it: the unit test
    gives the sidebar the host's marks and moves the test's clock.
    Sessions on this machine and on
    Windows hosts alert at once, as before, also while you are at another
    Mac, since no other Mac's marks reach them: a session of the Mac mini
    itself rings there while you sit at the MacBook Pro. Not tried on two
    Macs: the unit tests give the sidebar the host's marks directly, and
    the scenario runs two Zeds on one Linux instance, where the keys and
    clicks come from `xdotool`. On the Macs the usage record tells what
    happened: an `alert-left-to-other-mac` on one Mac should have an
    `alert` of the same session within a few seconds on the other.
49. **A preview that waits to be drawn: what its link leaves
    (2026-11-18).** A preview from last time behind another tab
    still waits until Zed draws it, and its session's id stays in
    `opening` until then, for hours when you never switch to it. A click
    on its row brings it forward now, but its open still asks every 50 ms
    whether Zed drew the tab (`drawn_size`), on the main thread, as Zed's
    terminal tells nobody when it is first drawn; an event from
    `Terminal::set_size` would end the asking. Closing such a tab while
    it waits says "Couldn't start Claude: the tab closed" on its row,
    though nothing went wrong. A key pressed in the moment between the
    click that brings such a tab forward and its command (the next check
    and one file written, under 0.1 s) goes into its shell, and the
    preview then fails with "something was typed into the new terminal
    first".
50. **A tab of this machine shows its shell before the session
    (2026-11-19): closed for Claude sessions the same day; what it
    leaves.** The sidebar starts a session's tab on this machine by
    typing the attach script's command into a new shell (see "The attach
    scripts"), so the tab showed the shell before the script drew: for a
    frame the shell's prompt with the line of Zed's check that the shell
    is ready (`printf … __zed_init_command_ready_`), then an empty tab
    with its box, then the session, 0.17 s after a click on a running
    session and 0.3 s after one on "+" on a test instance. Until
    2026-11-19 the typed command (five rows with `zed-term`'s
    variables), "Attaching…" and Claude's own input row above the box
    showed on the way as well, 8 to 9 pictures in 0.35 s and 0.57 s; the
    tab's held size and its kept rows took those away (see "A preview or
    a session tab (local or SSH) that opens behind another tab"). The
    tab is now covered from when its shell is added until the script
    draws, as a preview's tab is (`TerminalView::cover_content`, see
    "The message box"), and the shell stays, with what relies on it:
    after `/exit`, Ctrl+Z or a Stop the tab is a shell again, with
    "Claude ended" and Reopen in its box; the shell gives `claude` the
    environment of your login shell, as the PATH that finds it; and the
    sidebar tells by the shell's process whether Claude still runs in
    the tab (`shell_in_front`, the link rules for local sessions). Two
    ways were open: cover the tab until the script's
    first output, as a preview's tab is covered
    (`TerminalView::cover_content`), which hides the shell's rows and
    keeps the shell; or run the script as the terminal's program, as on
    an SSH host, which takes the shell away and those three things with
    it. Since later on 2026-11-19 the tab of a Claude session runs the
    script as its program (see "Background, no linked tab, local" in the
    click table): it shows nothing of a shell and waits for none. What
    went with the shell: after Ctrl+Z, or `/exit` in a folder Claude
    Code doesn't trust, the tab closes, as on an SSH host, where it was
    a shell again; a script that ends with an error leaves "Terminal
    ended" with Reopen in the box where it said "Claude ended"; and the
    sidebar tells by the tab's task whether the script still runs. The
    tab also looks as Zed draws a terminal that runs a task, like the tab
    of an SSH session (`TerminalView::tab_content`, `is_dirty`,
    `tab_extra_context_menu_actions`; written down later on 2026-11-19,
    the change of that day's morning didn't say it): its icon is a grey
    play mark while the script runs, and a red cross once the script
    ended with an error, where it was the terminal icon; the tab carries
    the dot Zed gives an item with unsaved changes for as long as the
    script runs, where it had one only after a bell in the tab; and the
    tab's right-click menu has no "Rename", which `terminal::RenameTerminal`
    does nothing for either, where a name given that way stayed on the
    tab in place of the session's title. The tab's label still follows
    the session's title. A tab of pi, of a terminal and of a preview on
    this machine keeps the terminal icon and "Rename", so a panel with
    both shows two kinds of icons. Nothing else in the tab's menu or in
    the terminal's own menu depends on the task. The
    session's environment is the one Zed read from your login shell in
    the folder, kept while the project is open, where the typed command
    had that of a shell started for the tab: a change to your shell's
    configuration reaches new sessions once the project is opened again,
    and where the terminal settings name another shell than your login
    shell, the environment is the login shell's (on a test instance whose
    terminals run zsh and whose login shell is bash, a new session's
    commands had bash's PATH, with two more folders).
    Not checked on a Mac: that this environment finds `claude` there as
    your shell does (the sidebar's own `claude stop` on this machine runs
    with Zed's own environment, and finds it), and how long the tab
    takes now. The tabs whose command is still typed into a shell, pi's,
    a terminal's and a preview's, show the shell as before; a preview's
    is covered.
51. **A frame of folded rules when a tab connects to a session drawn for
    another width (2026-11-19).** `claude attach` first prints the
    session's screen as the session last drew it and then gives the
    session its terminal's size, so for one frame (about 17 ms) a tab of
    52 columns shows the rules of a screen drawn for 200 columns folded
    into six rows, with Claude's footer under them. It happens with every
    session that had another width: one started without a terminal, as
    `claude --bg` in a script or on another machine (Claude Code gives
    such a session 50 rows of 200 columns), or one last shown in a wider
    tab. A session takes the size of the terminal `claude --bg` starts
    in: measured on a test instance with Claude Code 2.1.322, a session
    started from a terminal of 48 by 52 had that size, one started with
    no terminal, also with `COLUMNS` and `LINES` set, 50 by 200. The
    attach script of a click on "+" runs `claude --bg` in the tab's
    terminal, which on an SSH host has no size yet when its `ssh` started
    before Zed drew the tab (4 of 10 clicks on a test instance), and the
    frame shows then. Not changed: the frame is Claude Code's own, and the
    new tab would need its size before its `ssh` starts, which the tabs
    gave up on 2026-11-06 (see "A preview or a session tab (local or SSH)
    that opens behind another tab").

52. **One list at a time on a host: what it leaves (2026-11-19).** A list
    that doesn't come holds up the host's other folders for the 30 seconds
    it is given, where it held up only its own folder before; the adapter
    is started again only when it has exited, so one that runs and never
    answers keeps every folder of the host on its old list, each waiting
    its turn for 30 seconds (not seen; an adapter that can't start fails
    at once). The folders no window has open take their turns between the
    open ones, so with many of them an open folder's list can wait for one
    of theirs. A change that two windows with the same folder notice a
    moment apart can list the folder twice. The reader's project needs
    its Agent Panel loaded, as each project needed its own before. The
    host still runs one server of Zed for each project of each window (63
    to 65 MB each, and one of the 128 inotify instances a user has by
    default on Ubuntu: a test host failed to watch 4 of 45 projects'
    folders, "Too many open files", with 84 Claude sessions of the same
    user running), which is how Zed connects. Nothing here was run on a
    Mac or against the devbox: the numbers come from a Linux test instance
    whose host is the instance itself.
53. **The message box: what the fixes of 2026-11-19 leave.** Found by the
    tests on a test instance on 2026-11-18 and the review of that day's
    fixes.
    When the box sends a command, Claude's own command menu shows above
    the box for about 0.2 s (5 rows, the conversation a few rows higher
    meanwhile): the box pastes the command, closes Claude's menu with
    Escape 150 ms later and presses Enter 150 ms after that, as Claude
    would otherwise run the first match of its menu (checked again with
    2.1.322 and 2.1.327: "/co" pasted with its Enter ran /copy, also with
    a space after it). Claude draws the menu above its input row, and the
    box can hide only as many rows as the terminal has beyond what shows
    (`BottomClip::extra_rows`, two more than the input row takes); hiding
    the menu would take showing rows of the terminal's history at the top
    in their place.
    A tab opened again for a running session shows, for about 0.2 s after
    0.2 s of an empty terminal, what `claude attach` draws until the
    session answers: the transcript, a rule, "❯", a rule and "Session is
    starting — showing its transcript until it appears", that input row
    above the box. The box doesn't know that screen, and Claude takes no
    message there. A message sent in that moment goes 0.6 s after Enter
    (612 to 630 ms in 12 rounds): Claude's input row has to show for
    0.3 s first (`SCREEN_SETTLE`), and the box looks every 0.1 s.
    A key in the box counts as you coming back to the tab
    (`claim_size_for_you`), so while you type the host is asked for the
    session's size once every 5 s (`SIZE_CLAIM_GAP`), one command over
    the shared connection each time; the fix of 2026-11-18 took away only
    the log entries that asking left while the connection was away. Each
    terminal output still has the box read the screen's rows several
    times, and each change of the session list has every box put
    Copilot's hidden text together again, tens of microseconds each.
    An Enter typed into the terminal of a tab that watches, after the
    sidebar or the box sent the Enter that takes the session back,
    reaches the session once it shows here.
    A message of `zed claude send` that doesn't go comes back into the
    box before your draft, as a waiting message of your own does: after
    10 s without Claude's input row, on a question, when Claude or the
    terminal ends, and with the first Escape of a stop. `send --wait`
    prints "sent" for it. Dropping it with a notice and failing the
    command would keep the draft as it is and lose the message for
    whoever sent it without `--wait`; neither is decided.
    /config of Claude Code 2.1.327 in a tab narrower than 46 columns
    (40 rows) reads as something else: its settings take two rows each
    there, Claude draws more of them than the tab has rows for, and the
    hint is below the last row (37 to 45 columns), or its last words are
    ("Esc to" at 30 and 31 columns; "Esc to go" at 32 to 36 is read).
    A question takes the keys once until Claude's input row shows in the
    tab again (`question_came`). A second question Claude asks before
    that, as after you answered the first on another Mac while this tab
    watched, reads as the first one here and leaves the keys in the box,
    which says "Claude is asking above".
    The test slots' stand-in for the API writes a reply's record with
    "id" first where the real API writes "model" first, which is what the
    transcript reader knows a reply by (`,"message":{"model":"` in
    `claude_sessions`): on a test slot a session's model, last reply and
    context size are never read, and a tab opened again for a long
    conversation, whose banner is out of the terminal, names the default
    model ("Opus" for a Haiku session). With the real API all 503 replies
    of a transcript of 2026-11-19 start with the model.
54. **Who looks at a window: what the window's own input leaves
    (2026-11-19).** A Mac counts as looking at the session in front for 3
    minutes after the last key press, click or scroll in its Zed window,
    so the Mac you just left for the one beside it still takes a turn
    that ends in those 3 minutes as seen, and neither Mac alerts: of the
    11 recorded alerts that led to the change, 5 came with the other Mac
    unused for 85 s or more, and those under 180 s would still be lost.
    The 3 minutes are there for watching Claude work without a key. A
    pointer that only moves is no input: reading a session for more than
    3 minutes without a key, a click or a scroll makes its turn's end
    alert and leave a mark, which goes with the next key (the machine's
    idle time counted the pointer). A key an input method takes without
    changing its text, as an arrow that moves in its list of words, is no
    input either; each letter it composes and each word it commits is
    one. That was not tried on a Mac with an input method: the test calls
    the window's input handler as the platform does, and which calls
    macOS makes for Escape or for the last letter deleted in a word was
    not looked at. On Linux and Windows the machine's
    idle time is unknown, so "away" never held there until now. A window
    that comes forward, or is in front as Zed starts, counts as looked at
    for 3 minutes when the machine counts as used, which with one keyboard
    for two Macs it does on the Mac you are not at: as after Zed restarts
    there, or a `zed claude` command brings its window forward; the same
    window then takes its front tabs' sessions back
    (`take_back_watched_tabs`). The box's claims of a session's size
    (`ClaudeInput::may_claim_size`, `used_since`) still go by the
    machine's idle time, though they mean "you use this tab": a tab that
    watches never claims, so with `zed-term` two Macs with one keyboard
    don't take a size from each other this way, and without it (a Windows
    host, a Zed from before 2026-10-23) they can. That use is left, as
    coming back and only moving the pointer claims the size back by it
    (2026-10-18), which the window's own input can't tell. Not tried on
    two Macs: the unit test moves the test's clock and scrolls in the
    window.
55. **A pinned session that stops: what its staying leaves
    (2026-11-19).** It stays in the list since that day (the user's
    decision, see "The list"; before, it left the list with its pin).
    Left: a stopped pinned session of an SSH host shows once the host is
    read, as the host's marks come with it (the next gap); the Ctrl-Tab
    switcher still has running sessions and open tabs only; and the half
    second in which a click on another row's Stop is held back after a
    stop also follows the stop of a pinned row, which leaves no gap for
    the rows below to move into unless it was the opened card. Seen on a
    Linux test instance with an SSH project (stopped with `zed claude
    stop`), not on a Mac. Sessions pinned before that day that had
    stopped come back with the update, all at once, as "pinned" means
    "shown" for them too: by the devbox's `marks.tsv` on 2026-11-19, 7
    sessions there had a pin: 3 ran, 2 were hidden as well and stay
    out, and the 2 others, stopped, come back, both in
    `/home/ubuntu/Dev/python/tmp` (last used 2026-11-07 and 2026-11-16). The pins of the
    sessions on each Mac itself are in that Mac's `claude_sidebar.json`
    and were not counted. "Unpin Session" lets such a row go.
56. **A host that isn't read has no marks (2026-11-19).** The marks of an
    SSH host's sessions are kept on the host and read with it, so the
    sessions a host not read ran last (see "Merging") show without them:
    a pinned one is not first, and moves there when the host's marks
    come (0.1 s after the list on a test instance, 2026-11-18), and, by
    the code, a hidden one shows until then. For a host none of whose
    projects is open that lasts until one opens. Keeping each host's
    marks in `claude_sidebar_remote.json` too would show them at once.
57. **The spinners' 30 turns a second are not measured on a Mac
    (2026-11-19).** See "Animations that go on": since that day the rows'
    one timer runs to fixed moments, which gives 30 draws a second on a
    60 Hz and on a 120 Hz screen where it gave 20 and 24. That is a test
    that plays the timer against a screen's frames, and one recording at
    60 frames a second on a Linux test instance (30.3 changes of a
    working session's badge a second, 21.3 before); no frames were
    counted on a Mac, and none at 120 Hz. With two or more sessions working the rows were drawn 40 to
    120 times a second before 2026-11-18, so the spinners still move in
    larger steps there than they did then (6 degrees for 1.5 to 4.5); a
    timer that is late by more than the time to the screen's next frame
    costs that step one frame, and the next one catches up.
58. **The prompt search on an SSH host: what it leaves (2026-11-19).**
    The script of a search the next key replaced still reads the folder
    it is in to its end, with that folder's worktrees, as a command for
    one folder did before 2026-11-19, and ends before the next folder.
    That ran in the unit tests and, over ssh, on a Linux host. On a macOS
    host neither that nor the script's `xargs -0` was tried (macOS has
    `xargs -0`, and its `sh` has `printf` built in). A search that runs
    out of time, or whose command fails, shows none of the host's matches
    and leaves a line in Zed's log; the list says nothing. A host's
    matches come once all its folders are read, which on a host that has
    just started takes about a minute for 10 GB of transcripts.
59. **Whether Claude works, as the box reads it, while a turn goes on
    (2026-11-19): found and closed the same day; what it leaves.** On a
    test instance on 2026-11-18 the box read Claude as idle in the middle
    of a turn, and `zed claude send --wait` came back 0.2 to 0.8 s after
    a message whose answer took 2.2 s. The screen in that moment
    (`sendwait.py` with a log line where the reading turns, 2026-11-19):
    Claude's input row, the reply's text coming in right above it with no
    spinner row, and the footer "⏵⏵ bypass permissions on (shift+tab to
    cycle) ·" in a tab of 52 columns, with no room for "esc to
    interrupt". See "Claude's input row" for the rule since
    (`footer_row_is_whole`): such a footer tells nothing, and the host's
    status decides. What it leaves: in a tab of 52 columns or fewer the
    end of a turn shows when the host tells it, so a waiting message with
    a file or a command goes that much later there, and on a host whose
    status doesn't come, as one that isn't read, Claude counts as working
    from its last spinner row on: the button stays Stop and such a
    message waits until you take it back with Escape (not seen; the
    host's status also decides on every screen that isn't Claude's input
    row). A turn that starts with a reply's text and no spinner row
    before it, in such a tab, reads as idle until the host tells
    otherwise (not seen: every turn of the test showed a spinner row
    first). A turn that is over while its agents run in the background
    reads as over, in such a tab, by Claude's row "Waiting for 1
    background agent to finish" as the conversation's last line; where
    that row doesn't show, as with `showTurnDuration` off in Claude
    Code's settings, or with something drawn between it and the input
    row, the host's busy counts and the button stays Stop until the
    agents ended (not captured in a real tab of that width). The host's
    status can't be placed in time against the screen, as the two come
    by different ways and the host's clock is another one, so two orders
    are still read wrong in such a tab, neither of them seen. A turn
    that starts before the host told the end of the one before it, as
    with a message sent in the 0.1 to 0.6 s the host is behind: the
    host's idle of the earlier turn comes after the new spinner row, and
    Claude reads as idle while the reply's text comes in, until the host
    says working. And a turn whose end the host tells while a reply's
    text shows with no spinner row, when a spinner row comes once more
    after that: Claude reads as working until the next turn. The widths
    are those of Claude Code 2.1.322 with the mode
    "bypass permissions on"; a version that leaves another number of
    empty columns at the edge moves the width from which the mode alone
    counts as whole (54 columns now) by as many. Not tried with the real
    API, nor on a Mac.
60. **Sessions kept with a worktree: what the change of 2026-11-19
    leaves.** The tab of a Claude session on an SSH host starts in the
    project's folder and its script goes on to the worktree (see "The
    attach scripts"). pi's and a terminal's scripts start where their tab
    does, so before the tab of a pi session or a terminal whose folder is
    a worktree the host is still asked whether it is there
    (`remote::existing_folder`, `folder check` in the log); their scripts
    would need the same step. `attach.ps1` takes the worktree as `-folder`
    and the commands' script for a Windows host tries both folders; neither
    was run on a Windows host, as none was at hand. With PowerShell 7.4 on
    Linux `attach.ps1` has no parse error, and its parameter line and
    folder step, run as `-File … open <id> [reopen] -folder <base64>` from
    a project's folder, went to a worktree with a space and Japanese in
    its name while it was there, and stayed for one that was gone; the
    command line Zed builds for a Windows host and Windows PowerShell 5.1
    were not part of that. The opens were timed on a Linux test instance,
    not on a Mac. A fork of a session kept with a worktree whose tab names no job
    links the first new session in the worktree, or else the first in the
    project's folder, where before only the folder the host had answered
    counted. So while the worktree is there, such a tab still takes a
    session someone else started in the project's folder around the click
    when the fork itself isn't listed once the tab has waited its 10 s, as
    a fork of a long conversation on a busy host; the sidebar would have
    to ask the host for the worktree again to tell.
    Found while testing it, the same before and after: a session of a
    removed worktree that was stopped doesn't start again on a click.
    Claude Code 2.1.322 still has it as a job, which the script attaches
    to, and the tab ends with an empty screen and "Terminal ended" in its
    box. By hand on a test instance, `claude attach <job>` from the
    project's folder said "Couldn't wake <job> — Workspace not trusted.
    <worktree> could not be resolved on disk." and ended with 1, and
    `claude --bg --resume <id>` there started a copy under a new job,
    which the script doesn't do for a job Claude Code knows. Why the tab
    doesn't show that message was not looked into. A session that still
    runs when its worktree goes opens and answers as before.
61. **A click kept while its project connects again: what it leaves
    (2026-11-19).** Only a click on a session is kept; a click on "+",
    a fork or a new terminal there is still told to try again. Moving the
    pointer doesn't count as going on, so a tab can open under a pointer
    that went elsewhere without a click. A click more than 30 seconds
    before the connection opens nothing, and the row says so only then.
    The wait asks every 0.2 s whether the project is connected, on the
    main thread, as nothing tells the sidebar's window of a connection.
    Not tried on a Mac that wakes: the unit tests drop the connection of
    a mock host. The open of a session that ran at the click waits for
    the host's next read (since later on 2026-11-19, see the click
    table), up to 3 seconds and the read after the connection, which is
    not measured on a Mac; a session that ended meanwhile for another
    reason than a Stop, as one Claude Code let go, gets no tab either,
    and as its row leaves the list it is opened from the search. A session that still runs opens with `take` as
    any click does, also when another Mac began to use it since the
    click: the tab there watches then, as after any click here.
62. **A tab that keeps its picture while its session stops: what it
    leaves (2026-11-19).** The hold lasts 2 seconds at most
    (`SCREEN_HOLD_LIMIT`, since later that day; before, as long as the
    stop took). A stop that takes longer, as on a host that just booted
    (up to 30 s), shows the tab's program again after that, so the lines
    `claude attach` prints as the session ends show before the tab closes,
    as they did before the hold; within the 2 seconds, what you type into
    the tab's terminal still reaches the session without showing. The box
    under the tab isn't held, and after 0.3 s without Claude's input row
    it would show the rows it hides; no stop on the test instance took
    that long. The unit test of the limit is the terminal's own: a stop
    that takes long can't be played in the sidebar's tests, where a
    command on the mock host holds up the test's one thread. A tab of the
    session in another window that the sidebar there hasn't linked, as
    one where you typed `claude attach`, isn't held.
63. **Projects that load behind after a start: what it leaves
    (2026-11-19).** See "Closing the window, quitting and starting Zed".
    * A host Zed has no connection to stays for the click: when the
      window's project in front is on this machine, none of the SSH
      projects behind loads, and their tabs come back at the first click
      on one of them, which connects and shows Zed's dialog, as before;
      the host's other projects then load by themselves. Connecting to a
      host without a dialog would have to answer what the dialog asks (a
      password, a host key, a server to install) or give up quietly, and
      a host that is asleep would hold the one load at a time for its
      time limit.
    * A project behind brings back its editors as its saved workspace
      has them. Zed starts a language server when a file of its language
      opens, so the servers of those files would start with the project,
      on this machine or on the host, where before they started when you
      switched to it. Neither checked nor measured: the test projects had
      no file open.
    * A project with more than one folder doesn't load behind
      (`group_folders` lists the projects of one folder), nor one whose
      saved sessions all ended; their tabs wait for the click.
    * Sessions in the home folder of this machine get no load behind.
      Their project is the one without a folder, which no window has in
      its list (`MultiWorkspace::ensure_project_group_state` leaves it
      out), so after a start it is no window's to load: a rule for which
      window loads it would be needed, and by the code the new project
      wouldn't get the saved workspace its waiting tabs name (one without
      a folder isn't found by its paths), so the tabs would come back only
      after the 60 seconds of `WINDOWS_RESTORED`. They wait for the click
      on one of them.
    * Zed's own ways to open a project, as the title bar's project
      picker, know nothing of a load behind:
      `MultiWorkspace::find_or_create_workspace` looks only at the
      projects the window has. Picking a project in the moment it loads
      behind, or connecting to a host with the picker in the moment the
      sidebar's look finds that connection, leaves two projects of the
      folder in the window, each with its server, and the tabs come back
      in the one with the saved workspace. Read from the code, not seen;
      Zed's code would have to note the projects that are opening
      (`open_remote_project_inner`, `Workspace::new_local`), which also
      serve the open that replaces a stale project.
    * After a host's reboot (see "The host reboots") the projects behind
      open anew only once a connection to the host runs again: with the
      window's project in front on this machine nothing makes one, and
      each project on the host waits for the click, as before. A stale
      project is tried once, so one whose opening failed, as while the
      host still starts, waits for the click too. When you switch to a
      stale project in the moment it opens anew behind and that opening
      fails, Zed's own Reconnect, which returned at once, has taken the
      project's Disconnected overlay away and nothing brings it back; a
      click on one of its sessions opens it.
    * Each window loads its own projects, one at a time; two windows
      load two at once.
    * Each project that joins the window starts the 60 seconds again
      after which a tab whose window didn't come back opens in another
      window (`WINDOWS_RESTORED`), so with ten projects loading such a
      tab opens some seconds later than before.
    * A project behind that Zed asks to trust (`show_worktree_trust_
      security_modal`) was not tried: the dialog opens in a project that
      isn't drawn and, by the code, takes the keys until the next frame
      gives them to the project in front (`on_focus_lost`).
    * Other code that gives the keys to a pane or panel of a project
      behind, as a panel that is added later, was not looked for beyond
      what the GUI run showed: the keys then go to the nearest part of
      the project in front that is still drawn when the next frame finds
      them gone (`focus_lost_restore_target`), not back to the box.
    * Not tried on a Mac: the times over a real network (the project
      took 449 and 571 ms in the recorded clicks, so eight projects load
      for some seconds, during which Zed's main thread does that work
      between frames), an input method's composition while a project
      loads, and a Windows host.
    * Seen with the build before, and not looked into: after a start,
      `zed claude open` of a session in a project behind opened the
      project, and the tab from last time that had been in front of that
      project came in front of the opened one (the command ended with
      its time limit, code 5, in 5 of 7 such opens before the change).
      With the projects loaded behind, the tab is there and the click
      only brings it forward.
    * Seen with both builds, and not looked into: with four tabs in the
      project in front, the tab that had the keys at quit didn't get
      them back after the start in 3 of 5 starts before the change and
      in 3 of 5 with it, and what was typed went nowhere. In one such
      start with the new build the keys were in that project's center
      pane, where Zed puts them as it restores the window, from the
      start on (a log line for each change of the focus). With two tabs
      it got them in each of 3 starts. So the scenario clicks into the
      box before it types.
64. **"Starting Claude…" by the attach script's title: what it leaves
    (2026-11-19).** The box says it from the title `claude (starting)`
    on (see "The message box"), which the script sets once it has looked
    whether the session runs: 0.15 s or more after it started on the
    devbox, and longer over a slow connection, a time in which the tab
    is empty and its box says nothing, as in a tab that attaches. Zed
    hands a tab's titles on in steps of 4 ms and the box sees the last
    of a step, so a title the script replaces within that time would be
    missed; the script's next title comes after `claude --bg` or after
    the keeper started, and none was seen to be missed in the unit
    tests, which write the titles one by one. Not tried in a window, on
    a Mac or on an SSH host: the unit tests run the script against a
    stand-in for `claude` and write the title into a test terminal.
    `attach.ps1` was parsed with PowerShell 7.7 on Linux and not run on
    a Windows host. A tab that starts its session again after its
    connection dropped (`open <id> again`) now says it too.

65. **A project with a Python environment: settled on 2026-11-22, no
    Claude session has it.** The owner chose the first of the two rules
    below: the sidebar's task for a Claude tab sets
    `without_python_activation` on `SpawnInTerminal`, and
    `Project::create_terminal_task` then looks for no toolchain, so the
    tab runs the attach script itself, on this machine and on an SSH
    host, and every Claude session has the login shell's environment.
    The shell of a preview, whose script starts Claude with the first
    message, doesn't activate the environment either
    (`create_terminal_shell_without_python_activation`).
    Claude activates a `.venv` itself when it needs Python. Tabs of
    other agents and Zed's own tasks and terminals are as they were.
    What was found on 2026-11-19, kept for the record: a Claude tab of
    this machine still started through a shell, and a session started
    ahead had another environment than one a click started. Found by
    review, by reading the code; not seen on a test instance, whose
    projects have no Python environment, nor on a Mac. Zed wraps a
    terminal task of a folder whose worktree has an active Python
    toolchain, as a `.venv` it found once a Python file was open, when
    `terminal.detect_venv` is on, as it is by default: the tab runs
    `<your shell> -i -c "<the activation>; sh …/attach.sh open <id>
    take"` (`Project::create_terminal_task` in
    `crates/project/src/terminals.rs`), on this machine and on an SSH
    host. So in such a project the tab of a Claude session on this
    machine waits for an interactive shell to read its configuration, the
    wait the change of 2026-11-19 took away elsewhere (184 ms on the Mac
    mini), and what that configuration prints shows in the tab, which is
    no longer covered. And a session a click starts there, as one that
    didn't run, gets the activated environment, as it did when the script
    was typed into a shell, while a session started ahead of a click on
    "+" (`ready.sh`, run with the environment Zed read from your login
    shell) doesn't: on an SSH host since 2026-11-13, on this machine
    since 2026-11-19. Two rules were possible, and the choice was the
    owner's. One: the sidebar's Claude tabs take no activation (a field
    on `SpawnInTerminal` that `create_terminal_task` honours), so every
    tab runs the script itself and every session has the login shell's
    environment; a session a click starts then no longer has the
    project's Python first on its PATH. Two: keep the activation, and run
    `ready.sh` through the same shell and activation, which keeps the
    wait in these projects and adds it to a session started ahead.

66. **A session started ahead on this machine and the list: not
    measured on a Mac (2026-11-19).** The list leaves a session started
    ahead out by its job, which the sidebar knows when `ready.sh` ends,
    while a session of this machine shows 50 ms after Claude Code wrote
    its registry file (`STATUS_WATCH_LATENCY`). A review asked whether a
    row could come and go under the project while the pointer rests on
    "+". On a test instance it doesn't: in 10 recorded clicks after a
    rest of 0.4 s the list had the same rows in every frame until the
    click (60 frames a second, the list's rows counted in each frame of
    the lab's `new-rest` recording), and in 5 starts by hand the registry file came 7 to
    35 ms after `claude --bg` returned, after which `ready.sh` only
    writes a file and starts two programs in the background. A row would
    show only where Claude Code wrote the file more than about 50 ms
    before `claude --bg` returns, which another version of it or a Mac
    may do; nothing hides such a row then.
67. **A session that runs in a terminal the sidebar didn't start on an
    SSH host: its conversation can't be read in Zed.** A click on its
    row opens its project and says "Runs in another terminal on <host>"
    (since 2026-11-21, see "Click on a row"). No tab can attach to such a
    `claude`, and the preview that shows a stopped session's conversation
    reads the transcript on this machine only, so the click shows where
    the session is and not what it says. Stopping it there, or its Stop
    button here, makes it a stopped session, which a click opens.
    A session in the host's home folder, or one whose folder is gone,
    opens nothing, and its row says so. After a restart of Zed the
    project such a click opened comes back as any project of the window,
    and its empty terminal panel gets a shell, as every project without
    tabs does: which folders were opened only to show a session is kept
    for the run of Zed (`shown_folders`; found by review on 2026-11-21,
    left as it is). The same holds only for these
    sessions: a click on a session of the host's home folder that the
    sidebar started (a background session, or a stopped one) still opens
    the home folder as an SSH project, with the tab in it
    (`start_in_terminal`, `open_remote_folder_for`, read in the code on
    2026-11-21, not tried), where a session of this machine's home
    folder gets the project without a folder. Zed has no SSH project
    without a folder, so such a tab would need a project of another
    folder of the host to open in.
68. **A click on a project's header: the owner chose on 2026-11-22 to
    keep it as it is.** The other choice offered was the fold of before,
    with "show this project alone" in the right-click menu. What the
    record showed when it was asked: since 2026-11-16 it shows the
    project alone with its stopped sessions, and the next click shows all projects again; before, it
    folded the project. The Mac mini's usage record of 13 to 21 November
    has 21 header clicks, 16 of them since that change: once on purpose
    (2026-11-21 15:19:16, three stopped sessions of the project opened
    in the 14 s after), twice with a stay of 14 s and 2 min, five times
    clicked back within 0.7 to 3.4 s, once 0.15 s after a Stop moved
    the rows up under the pointer (2026-11-21 17:49:03), and once while
    a search ("book") showed every project open, where the click does
    nothing (2026-11-17 00:26:06; the record has `no-effect` for it
    since 2026-11-21). Of the three folds before the change, two were
    undone within 0.7 s. The record doesn't tell what the quick clicks
    back were for, so the click is as it was; `alone` and `searching` on
    `fold-project` tell the next reader which of them each click was.
69. **The usage record has no keys typed into a Claude tab's terminal.**
    It tells when the keys go to the terminal and come back
    (`keys-to-terminal`, `keys-to-box`, since 2026-11-21), and an Escape
    or Ctrl+C there while Claude works shows as the `status` change it
    makes. Which keys the terminal got in between, as the two Escapes
    and the arrows of a going back done there, isn't recorded:
    `stop_key_in_terminal` and the terminal's key handlers write no
    line.

70. **The message box at Claude's questions and commands: what the
    fixes of 2026-11-21 leave.** From the sweep of that day (Claude Code
    2.1.330).
    Keys pressed between a command's Enter and the picker it opens stay
    in the box: Down does nothing there and Up shows the last message
    sent. The picker of /model takes the keys the moment it shows
    (`answers_command`), which over SSH is some tenths of a second after
    the Enter (while Claude is idle the box first closes Claude's menu,
    2 keys 150 ms apart); the usage record of 2026-11-13 has three Downs
    1.4 to 3.2 s after /model on the Mac mini, from before the picker
    took the keys by itself. Holding such keys for the picker needs a
    rule for the commands that open none (Up after /clear is the box's
    history), which was not made.
    "/con" and Enter completes to "/config " and needs a second Enter,
    where Claude Code runs /config, the first match of its menu: the
    box's menu (the Agent Panel's, `completion_provider.rs` in
    `agent_ui`) inserts a command that takes an input with a space and
    waits for the input. "/co", "/re", "/st" and "/us" with Enter run
    /copy, /recap, /status and /usage at once. Not changed.
    A message with images or files still waits until Claude is done,
    which can be long: see "Enter while Claude works" for what Claude
    Code does with one it queues during a tool call. Cmd+Shift+Enter
    stops Claude and sends it at once.
    Whether a command runs while Claude works is a list in the code
    (`RUNS_WHILE_CLAUDE_WORKS`), measured with Claude Code 2.1.330: a
    later version that queues one of them takes a message sent after
    it into the running turn again, and one that runs more of them at
    once still gets those from the box at the turn's end. /rename,
    /color and /sandbox ran at once in the measurement and are not on
    the list, as what they showed wasn't looked at.
    While a message waits behind a question, the arrows and Enter of
    the empty box hand nothing over: Ctrl+G or the Answer button do.
    In the 1.5 s after a question got the keys without an act of yours
    at it, a digit typed for the question goes into the box, and the
    keys with it, also when you had read the question that fast (as
    a word for the question's own text field typed 0.3 s after it took
    the keys, which then needs Ctrl+G and typing again); and Up and
    Enter within half a second pick nothing, as the Enter goes nowhere
    (the bottom row says to press it again). The times are set against
    the reviews' probes, a message begun 0.5 s and 1 s after the
    question showed and two Enters 120 ms apart. A click on the
    terminal that already has the keys doesn't end that moment.
    What shows within 3 s of a command Claude isn't known to have
    taken gets the keys of an empty box (for /status in a narrow tab):
    a screen that only passes there, as Claude's menu over a slow
    connection, would get them too if it stayed 0.3 s, until Claude's
    input row is back. Not seen on a test instance.
    Not pressed on a Mac: every key of these fixes was pressed on Linux
    test instances, where Enter, Escape, the arrows, Ctrl+G and
    Shift+Tab are bound as on the Mac.

71. **Claude's grey suggestion for the next message: not seen under the
    box (2026-11-21).** What Claude draws dim in its input row reads as
    an empty row since 2026-11-21, as its hints are drawn ("Press up to
    edit queued messages"). Whether Claude draws its suggestion of a next
    message with that attribute isn't known: the owner's sessions run
    through Bedrock, where suggestions are off unless
    `CLAUDE_CODE_ENABLE_PROMPT_SUGGESTION` is set, and the test stand-in
    makes none. Drawn in a grey colour instead, it would read as text
    that waits in Claude's input row: the box would say so, an Escape in
    the empty box would not reach Claude meanwhile, and a message you
    send would put it into the box's history first.
72. **Text the box doesn't know, taken from Claude's input row, has a line
    break where Claude wrapped a row (2026-11-21).** The rows don't tell
    a wrapped line from a new one. It shows in the box before anything
    goes, so you can join the lines. A message of the session or of this
    box comes back as it was sent.
73. **A message or a command Claude kept in its input row stays there
    (2026-11-21, changed 2026-11-22).** Nothing comes back into the box
    because time passed. Until 2026-11-22 a message Claude didn't take
    got a second Enter 0.8 s after its echo and came back after about
    4 s (`message_not_taken`), both on a terminal at rest. This gap said
    then, from reading the code, that a connection that stalls right
    after the paste's echo gives the same picture as a Claude that kept
    the message; on 2026-11-22 the scenario of the lagging connection
    made it happen in 2 runs of 10, and Claude got a long message twice
    (see "How a message goes into Claude's input row"). Now the text
    stays in the row until you send or empty it in the terminal
    (Ctrl+G); from 5 s after the paste the bottom row says "Your message
    is still in Claude's input row", and the next message waits for the
    row to show without it, 10 s, and then comes back into the box with
    the reason (2026-11-23). A message no screen shows as the box wrote
    it holds the next one back until the screen that Claude draws when
    the box asks for one shows the row without it (2026-11-24, known
    gap 87). After a
    command the next message still
    comes back with "Claude hasn't taken the command before it yet".
    A lone "!", the one text on record that Claude keeps, is no longer
    pasted at all: it stays in the box, which says why (2026-11-22).
    For text Claude keeps that the box can't know by its words, no case
    of which is on record, this is worse than before on a good link:
    the text no longer comes back into the box after about 4 s with
    "Claude didn't take the message. It is back in the box."; the box
    stays empty, the note tells after 5 s, Escape in the box changes
    nothing, and the messages behind it don't go until the row is
    emptied in the terminal.
    What can still go wrong: the second Enter for a message of nothing
    but image files' paths goes on what the box knows of Claude Code
    2.1.330 (`names_images`). A version that takes such a message with the first
    Enter would get the second one on whatever it shows by then, over a
    screen that lags, as this version does when the paste and the Enter
    reach it 2 ms or more apart (the usage record's `enter-again` tells
    each second Enter), and one that keeps a message the box doesn't know
    for that kind would leave it in the row, with the note. The Enter
    after "Pasting…" still goes by time (0.8 s, the terminal at rest
    for 0.3 s); the box never read that word in a real Zed. A message of
    several pastes of which an earlier one ends as an image file's name
    and the last one doesn't was not tried when this was written: it is
    the owner's message of 2026-11-23 19:20, which stayed in the row with
    its last line first and blocked the tab (known gap 87). And on a screen that still shows a
    message Claude took, more than 5 s after the paste (over the lagging
    link it showed the message until 6.2 to 6.5 s after the paste in 8
    of 345 sends), the note shows until the screen catches up, and a
    message sent right then waits for that; when the screen stays
    behind for 10 s more, it comes back into the box.
    No cheap and certain way to tell a message Claude kept from a screen
    that lags was found. The screen has no mark of its age. A mark typed
    behind the Enter was built and not shipped (2026-11-22, see the same
    row). The transcript's part of knowing a message taken has no unit
    test, as the tests' store has no session; and a message whose sign
    never shows, as when the conversation scrolled the same moment,
    holds the next one back for 5 s.
74. **Keys of Claude Code the box doesn't have (found in the sweep of
    2026-11-21, each drawn in a terminal outside Zed with Claude Code
    2.1.330).** "?" at an empty input row shows Claude's panel of
    shortcuts under its input row, in place of its footer, both of which
    the box hides; in the box "?" is text. Ctrl+S stashes the text of
    Claude's input row and brings it back; the box has no stash. Claude's
    Ctrl+G and Ctrl+X Ctrl+E open the input row's text, or the plan of a
    plan question ("ctrl+g to edit in Vim"), in `$EDITOR`; Ctrl+G is the
    box's key for the terminal, and no other key reaches Claude's. Left
    at an empty input row shows Claude's view of its sessions; in the box
    it is the editor's key, see "Keys". Tab
    takes Claude's grey suggestion of a next message, which shows in the
    input row the box hides (off by default on Bedrock, where the owner's
    sessions run; see gap 71 for how such a suggestion reads). Ctrl+Z and Ctrl+D never go to Claude from the box. On Linux
    and Windows the keys of "Keys" that are Zed's own there (Ctrl+C,
    Ctrl+O, Ctrl+T, Ctrl+R, Ctrl+L, Ctrl+U, Ctrl+J, Alt+T, Ctrl+X chords)
    have no binding. None of the Mac's new bindings was pressed on a Mac;
    what to press once with Pinyin on is listed under "Keys".
75. **Up in the box has only the session's own messages (sweep of
    2026-11-21).** Claude's Up goes through its history file on the host,
    which has the messages of the folder's other sessions and the drafts
    two Escapes cleared ("History 3/3"); the box's history is what this
    box sent and the session's transcript. A draft two Escapes or Ctrl+C
    cleared in the box comes back with Undo, until the box is used for
    something else, and isn't in its history.
76. **Someone else's text in Claude's input row, and a message from the
    box (2026-11-21).** Text typed in another terminal attached to the
    session, or on another Mac, stays in Claude's input row under the
    box, which says that text waits there. A message sent from the box
    waits only while that text changed in the last 2 s; sent into a
    longer pause, it clears the half sentence there and puts it into
    this box's history, where the one who typed it doesn't find it. The
    box can't tell a pause from the end.
77. **A click on the box's mode tag: settled on 2026-11-22, it only
    puts the keys into the box.** The owner chose it from the two
    offered (the other: go on as Claude's next mode); the mode changes
    by Shift+Tab, as in Claude Code. What led there, as written on
    2026-11-21: a click was Claude's next mode, one Shift+Tab. The Mac
    mini's usage record of 13 to 21 November has 15 clicks on the tag
    and no Shift+Tab in the box: three rounds of exactly five clicks
    within 2.8 to 3.6 s (2026-11-15 22:57:12, 2026-11-18 23:31:22,
    2026-11-19 23:53:14). Each round went from "Bypass" through all five
    modes back to "Bypass" (the transcripts name the mode of the message
    before and of the one after: `bypassPermissions` both times), each
    began with an empty box, and each had a quote copied from Claude's
    answer pasted into the box within seconds ("What I tested";
    "executor ids mapped to their job lists"; two lines of Python). So
    no round was meant to change the mode: the first click, on the tag
    right under where a click puts the keys into an empty box, changed
    it, and four more brought it back. For some hours of 2026-11-21 a
    click opened a menu of the five modes instead, and for the mode
    picked the box pressed Shift+Tab, read the mode in Claude's footer
    and went on until it was that one. A reviewer tried it in a real
    Zed, and it came out again, as it was worse than what it replaced.
    Claude Code has no way to set a mode, only its next one, so a pick
    is as many presses as the footer tells, and the footer comes late
    on a slow link: with the tab's `ssh` held for 2.5 s a pick of
    "Manual mode" from plan mode pressed once, gave up after 1.5 s with
    "Claude has no “Manual mode” in this session", and left Claude in
    bypass permissions when the key arrived; with 150 ms more on each
    packet, a second pick 0.8 to 1 s after the first counted from a
    footer that didn't show the first one's last press yet, went one
    mode too far (twice to bypass permissions) and recorded that it
    reached its mode; and a message sent 0.16 s after a pick ran in the
    mode before it (2 of 3). The menu also opened upward over the box's
    first line, with "Bypass permissions" as its last entry, so the slip
    it was made for, a click on the tag and then one into the box,
    picked bypass permissions. A picker that holds would have to keep
    every key and message back until the footer shows the mode picked,
    take one pick at a time, and sit where no click into the box lands,
    for a tag nobody clicked on purpose in eight days. What a click
    should do was the owner's to say: go on as Claude's next mode; do
    nothing, with the tag only showing the mode and Shift+Tab changing
    it; or ask before it changes the mode.
78. **A message pasted into a connection that Zed then gives up on is
    lost (2026-11-22).** With all packets lost from before the Enter for
    48 s on a test instance, Zed missed five heartbeats, connected anew
    and the tab's `ssh` started again: the paste, which had not left
    this machine, was gone, and Claude never got the message. The box
    says "Sent, Claude hasn't shown it yet" after 5 s and, once the
    connection was made anew, "Claude hasn't shown your message", and
    Up has it; it does not bring the message back into the box by
    itself, as a message Claude did get before the stall, with nothing
    on the new screen to show it, would then go twice. After 8 s
    without packets the connection holds: the message arrived 15 s
    after the Enter, and the note went.
79. **The search window: what it leaves (2026-11-22).**
    It finds what the sidebar held when it opened: a session that starts
    or stops while it is open shows as it was, and one that appears
    meanwhile shows only once the window is opened again. A phrase that a
    line break splits in a message is not found. Only the connected SSH
    hosts of the window are searched for messages, as by the sidebar's
    box, and the window doesn't say which hosts it left out; a host whose
    search fails or runs out of time shows no match, with a line in Zed's
    log (gap 58). Messages of a pi session and what a terminal showed
    aren't searched: they are found by title. Claude's thinking and the
    subagents' transcripts aren't searched. A message of yours in a
    transcript from before Claude Code marked them (`promptSource`) is not
    found, as in the sidebar's box. A text of more than 200 characters is
    not searched for in the messages. A session a host finds that the
    sidebar doesn't list yet isn't shown until it is listed. With a very
    slow host and more than 20 sessions found on this machine, the host's
    sessions are behind "Show all".
    The index: a search that comes to an index file another reader holds
    doesn't find what is new in that transcript; the next one does. A
    transcript replaced by one that has the same first line and the same
    64 bytes where the index ended isn't noticed. A machine's first
    reading of its transcripts takes what its disk takes, 43 s for 9.3 GB
    on the devbox at the lowest priority; the idle class for the
    disk has an effect only with the BFQ scheduler. The index files of a
    folder that is asked for no more stay (0.2 % of what the transcripts
    took). The index's code ran on Linux alone: nobody ran it in a Zed on macOS or
    Windows, nor `zed-term search` on a Mac that is an SSH host.
    A host without this Zed's `zed-term` is searched by the script, with
    its limits: a minute for 8.8 GB that aren't in the file cache, 16 to
    39 s over 1.9 GB with macOS's `grep`; a text with letters outside
    ASCII found in any case only where the host's `grep` runs in a UTF-8
    locale; of a record longer than 64 KB no line, as of a message of
    yours with an image, and no match in an answer of Claude's that long;
    three of a transcript's records of Claude's looked at. A Windows host
    is not searched at all.
    Nobody pressed Cmd+Alt+Shift+O on a Mac: the action ran through its
    Linux key in a test Zed. An input method's unconfirmed text is left
    out by the function the sidebar's box uses, which has a test there and
    none in the window.
80. **A Stop on a row older than what its host runs: what the tab that
    opens again has lost (2026-11-22).** The tabs close at the Stop
    click, before the host is read. When the host then says that the
    session's job runs another conversation after `/clear`, which the
    list had not read yet (0.3 to 0.6 s after `/clear` on a test
    instance, longer over a slow link), the tab of this window opens
    again for that conversation, about 0.1 s later. Text that was in its
    box is the draft of the conversation before `/clear`, a tab of the
    session in another window stays closed, and the tab is a new one,
    behind the tab that is in front by then. Until 2026-11-22 the tab
    stayed as it was.
81. **A click on the Stop button of a session whose terminal runs Claude
    itself did nothing in the test Zed (2026-11-22).** In a terminal of
    this machine without `zed-term`, `claude` typed into it has the
    terminal's tab and the card; with the pointer on the card's Stop
    button, which shows, an xdotool click left no `stop-session` line,
    with the build before as well, in each of five runs. `zed claude
    stop` stopped the session, and the scenario goes on with it
    (`a_claude_typed_into_a_terminal`). Not looked into; a terminal the
    sidebar keeps, as on a machine with `zed-term`, takes the click.
82. **A stopped session that comes back after a failed stop has lost its
    mark (2026-11-22).** The "finished" or "needs you" mark of a session
    goes at the Stop click with its row. When the stop fails the row
    comes back without it.

83. **A frame of Claude's that the link cuts in two reads as a screen
    the box can't read (2026-11-22).** Over netem with 150 ms and
    200 kbit/s the bottom row said "Claude shows something above" for
    about 2 s while a long message went, in 2 of 40 runs of
    `a_message_over_a_lagging_connection_goes_once` with a build that
    typed a mark, and once on the build before it. The terminal had the
    first part of the frame in which Claude takes the message, the
    message in the conversation and the spinner, and under it still the
    last two rows of the tall input row from before, the lower rule and
    the footer; the upper rule and the "❯" row came after a gap of
    seconds in the output. Replayed from what Claude Code 2.1.330 writes
    for that message in a terminal outside Zed, 12.5 kB, the bottom of
    the screen reads so at 54 of 198 cuts, one stretch of 3.5 kB. Claude
    Code marked none of its frames there as one piece (no CSI ? 2026),
    so the terminal can't tell a cut frame from a whole one. The message
    went once each time. The box also took that screen for the sign
    that Claude has the message, as the input row no longer showed it,
    which was true there; since 2026-11-23 only a screen that shows the
    input row counts for that. Whether the keys went to the terminal in
    those 2 s was not looked at. The note is not changed.

84. **Text typed into the session from another terminal right before a
    message from the box (2026-11-23).** A terminal attached to the same
    session types half a sentence 1.5 s after the box sent a long
    message, and the box sends the next message a second later (the
    reviewer's `r3b.py`, netem). What is typed there reaches the box's
    screen later than the box decides. On main (2f61edf662) the second
    Enter, which went by time, sent the other terminal's half sentence to
    the model as a message of its own (3 rounds of 3 at 150 ms and
    200 kbit/s); the box's message was pasted behind the half sentence in
    1 round of 6 ("half a sentence 2 typed in the other termisay only
    BOX2"); and at 250 ms and 80 kbit/s the long message came back into
    the box by time, 2 rounds of 2, and the other terminal's sentence
    never arrived. With the rules of 2026-11-22 and no second Enter the
    box's message was pasted behind the half sentence in 6 rounds of 9.
    Since the box gives the screen 0.3 s after it showed the message
    before taken (2026-11-23): none of 7 rounds at 150 ms and 200 kbit/s,
    where the half sentence goes into the box's history ("The text in
    Claude's input row is in the history"), as text typed elsewhere that
    stood for 2 s does, and the box's message goes alone (5 rounds) or
    comes back with "Claude's input row holds text that didn't go away"
    (2 rounds); at 250 ms and 80 kbit/s it was still pasted behind the
    half sentence, 1 round of 1. The other terminal's sentence is cut in
    two in every round on every build. Closing it would take pasting
    without Enter, reading the paste's echo and pressing Enter only for
    a row that shows the message alone, which delays every message by
    the link's round trip; not built.
85. **Escape typed at a panel of Claude's, and the key typed next, read by
    Claude as one key (2026-11-23).** The keys are in the terminal, at
    the panel of /effort; you press Escape and, 1.5 s later, type a
    message and Enter. When Claude's processes don't read in between,
    Escape and the first letter reach Claude in one piece: it reads
    Alt+s, the panel ignores that and the letters after it, and the
    Enter saves what the panel offers ("Set effort level to medium (saved
    as your default for new sessions)"); the message is lost. Seen in 3
    of 420 runs of `typed_commands_with_arguments` on a machine with six
    test windows at work, in builds with and without the command's second
    Enter, and in none of 120 runs of main's build (1b3b9abe95) under the
    same load; with Claude's processes paused for those 1.5 s (SIGSTOP)
    it happens every time, with main's build too, and in a terminal
    outside Zed when Escape and "s" come in one write. In the run whose
    usage record was kept, the keys were in the terminal from the panel's
    start to its end and the box sent nothing. The terminal writes these
    keys, the box has no part in them, and what paused Claude in the 3
    runs isn't known. Left.
86. **A message the box pastes onto a question it hasn't seen yet
    becomes the question's answer, and the box says nothing
    (2026-11-23).** A review made it with a delay on the SSH traffic
    alone, 1000 or 1500 ms each way: another terminal attached to the
    same session sends "please pick red or blue N", Claude's question
    comes about 1.3 s later, and the box's Enter goes 0.4 to 1.2 s after
    the other terminal's, while the box's screen still shows Claude
    idle. In 6 rounds of 7 the conversation then showed "Which color do
    you like? → say only RACE0", Claude's transcript has no such
    message, and the box was empty with no note; the build before the
    command's second Enter did it in 7 of 7. With 250 to 600 ms each way
    the paste came while Claude still worked and went into its queue,
    once each, 8 rounds of 8. In a terminal outside Zed a message's
    paste and Enter on a question pick its first answer and drop the
    text; a command's paste, Escape and Enter decline the question, and
    the command doesn't run. The box counts both as taken: a question
    that shows where Claude was idle at the paste, and Claude at work
    where it was idle at the paste, are its signs that Claude took the
    message, and here the question, or the work, is the other
    terminal's. What would be right, not built: with a question on the
    screen only a line of the message in the conversation or in the
    transcript counts as taken, and when the answer's row shows the
    message's text, the bottom row says that the message became the
    answer to Claude's question. The review's records are
    `r6c2.py`, `r6c2.out`, `r6c2-before.out`, `r6c.out` and `p6a.out`.
87. **Image files' names in a message: what the cut pastes leave
    (2026-11-23).** On 2026-11-23 at 19:20 the owner sent a message with
    two pasted images in its first two lines; Claude Code read the paste
    that ended with an image file's name as a file, put it into its
    input row behind the paste written after it and dropped the Enter.
    The message stayed in the hidden row with its last line first, the
    box said "Sent, Claude hasn't shown it yet" for as long as the tab
    lived, and every message after it came back with "Claude hasn't
    shown the message before this one yet" (see "How a message goes into
    Claude's input row"). Since that evening no paste of the box holds an
    image file's extension whole, and a row with other text than the
    message ends the box's look for it; since 2026-11-24, after two
    reviews of that evening's build, the next message goes behind a
    paste no screen showed on the screen that Claude draws when the box
    asks for one with Ctrl+L, 15 s after the paste: when it shows
    Claude's input row without the paste, or with a part of it that
    doesn't change for 5 s. It comes back only when nothing is drawn
    within 5 s of the key.
    What is left:
    A message of nothing but image files' paths still goes with the
    names whole and a second Enter. When Claude can read some of the
    files and not the others ("/tmp/…/a.png /tmp/…/nope.png"), its row
    shows "[Image #1] /tmp/…/nope.png", which the box knows neither as
    its message nor as images alone: no second Enter goes, the bottom
    row says "Text waits in Claude's input" 5 s after the send, and the
    next message takes the text out into the history
    (`text_claude_keeps_in_another_form_doesnt_block_the_tab` makes the
    dead end's state this way); the message itself is not sent. Such a
    message of more than two lines or 400 characters goes in several
    pastes that Claude reads one by one, and their order in the row was
    not tried. A file in the root folder with a blank in its name ("/my
    shot.png") counts as a command with its input, and a path with " @"
    in it as a sentence with a mention: both are cut and go as text. A
    file in the root folder without a blank ("/rootshot.png") counts as
    an image path alone, Claude attaches nothing for it, and it goes as
    text by the second Enter; so do a path under the home folder
    ("~/a.png") and one with words in it ("~/Desktop 里面的 a.png"), as
    Claude reads no "~" (a review, 2026-11-24). Left as they are.
    A name with a backslash inside its extension ("shot.p\ng") is not
    cut, and Claude reads it without the backslash: not tried.
    The cut goes on what Claude Code 2.1.330's bundled script does. A
    version that joins pastes written back to back before it looks at
    them would read the names again; the rules for a paste no screen
    shows are what then keeps the tab usable.
    The image of a mention is attached only up to a size of Claude
    Code's own, 262,144 bytes: a mentioned file of that size had its
    image attached and one of 262,145 bytes not (Claude Code 2.1.330 in
    a terminal outside Zed on a Linux test machine, a review of
    2026-11-24; `MENTION_ATTACHES_UP_TO` in `box_send_scenarios.py`
    asserts both sides). The text keeps the path, and the model has no
    picture unless it reads the file itself. The owner's second
    screenshot of that message, 395 KB, was not attached, typed or sent
    from the box, on every build of the box. His own sessions on the
    devbox show how often that is so (transcripts of the six days up to
    2026-11-24, counted in that review): of 35 mentioned screenshots,
    Claude Code attached 18, the model read 12 itself with its Read tool
    right after the message, and 5 were neither attached nor read within
    the next 12 records. The box uploads a pasted image as it is;
    whether it should make it smaller is the owner's to decide, and
    nothing was changed.
    A paste no screen shows: the screen the box decides on is the one
    Claude draws for the Ctrl+L, taken to be there once output came
    after the key and the terminal rested for half a second. Over a link
    that is many seconds behind, output from before the paste can still
    be on its way when the key is written, and a gap of half a second in
    it passes for that screen; when it shows the row empty, the next
    message goes into the row behind the earlier one if that one is
    still to come. It goes without its Enter, which follows only when
    the row shows the message alone, so the two don't reach Claude as
    one: the message stays in the row behind the earlier text, with
    "Your message is still in Claude's input row", until you send or
    clear it in the terminal (Ctrl+G), and the messages after it come
    back while it is there. A message taller than the row shows counts
    as alone by its end, and a command goes with its own keys: those
    can still join. The terminal has no mark of a screen's age (known
    gap 73). A
    link shared with two other sessions, where a review had the echo of
    a kept paste 21 s late, was not made again; with the link's queue
    filled by eight transfers the echo came 49 s late, see the row above
    for what the box did then. Where Claude shows a panel, a list or a
    question that the box's picture is behind of, Claude draws nothing
    for the key, and the message comes back saying that the connection
    may be down, which isn't so then; Ctrl+G, which the note names,
    shows what is there. In a tab whose Claude runs in the terminal by
    itself, where the conversation is the terminal's scrollback, what
    the redraw leaves in that scrollback was not measured. And a message
    that comes back because nothing was drawn comes back 5 s after each
    try, until a screen comes or the tab's connection is made anew.
    Not tried on a Mac, nor with a session on another machine than the
    one Zed runs on over a real network.

## Tests

* Status timing: `~/e2e-sb/scenarios/statlat.py <slot> <session> <local|remote>`
  sends a session messages through `zed claude send` and prints how long
  after Claude wrote the new status into its registry file the row's badge
  changed (`zed claude rows`), for the start and the end of each turn. The
  host's sshd needs `MaxSessions 64`, as the devbox has (see the gap
  above). `scene.py <slot> <out dir>` builds a busy sidebar in a slot (this
  machine and the SSH host, three folders, sessions working, asking, idle,
  stopped and forked) and leaves Zed running; `rec.py <slot> <out dir>
  <action>...` records the sidebar while it moves or clicks and writes 12
  frames after each action side by side, to judge motion frame by frame.
* Switching to a session another Mac took: `switch_setup.py <slot>`
  starts three sessions on the slot's SSH host (two in one project, one
  in another), `other_mac.py <session> <rows> <cols>` takes one through
  `zed-term attach --take` in a pty of that size, as another Mac's tab
  does, and `switch_rec.py <slot> <out dir> <step>...` records the screen
  at 60 frames a second with wall clock times while `zed claude open`
  steps run, with every change of the sessions' pty sizes; `frames.py
  <out dir> <X,Y,W,H>` then lists, for each step, the frames in which that
  area changed and draws them side by side. In `~/e2e-sb/scenarios` since
  2026-11-15.
* How long a tab waits for the screen at its own size: `keeper_tick.py
  <zed-term's file> idle|chatty [rounds]` plays a Zed tab against
  `zed-term` alone, with no Zed. A keeper holds a program that printed
  40 lines at 52 by 48 and then prints nothing (`idle`) or a dot every
  40 ms (`chatty`), a tab connects from a pty without a size, as one Zed
  hasn't drawn, gets the screen, and 30 ms later its pty gets 52 by 48;
  the time from then to the screen coming again is printed for each
  round, with the median. With the click measurements of 2026-11-18
  (`lab-clicks`: `cases.py` for the clicks, `sizes.py` for the sizes of a
  session's own pty around a click, `restart.py` and `script_race.py` for
  a start with six tabs).
* Two Zeds with tabs of the same session, as two Macs: `two_zeds.py
  [--slots 1,2]` starts the second slot's Zed with the first slot's ssh
  key, so both list the same sessions, each with its own installation
  id, and counts in the keeper's log how often the session changes tabs:
  not at all while nobody touches a window, once for a click in the
  window whose tab in front watches, not at all for a tab in the back
  whose window is used, once for a click on the row. On Linux Zed can't
  tell how long ago the machine had input, so the build before
  2026-11-18 took the session back in every check there, as two Macs
  that both count the keys of one keyboard: with `--base` the scenario
  only counts (19 changes in 20 s). `two_zeds_clip.py <out.mp4>` records
  the second Zed while the first one's window is used. In
  `~/e2e-sb/ec2/regress.sh` since 2026-11-18.
* Which of two Macs alerts: `~/e2e-sb/scenarios/two_zeds_alerts.py
  [--slots 1,2] [--base] [--skip-idle] [--shots DIR]` (since 2026-11-19)
  starts two Zeds on one host as `two_zeds.py` does, a session in a tab
  in the back of the first one, behind another session's tab, and has it
  take a turn of 5 seconds three times: with neither window touched for
  more than 3 minutes, while the first Zed's window gets clicks and keys
  from `xdotool`, and while the second one's does. On Linux Zed can't
  tell the machine's idle time, so a Zed is in use by what its window
  got, as on the Macs since 2026-11-19. It reads from each Zed's usage
  record what the Zed did: both alert when neither is used, and the Zed
  used last alerts alone while the other writes
  `alert-left-to-other-mac` and keeps the unseen mark; before each of the
  last two turns it uses the window until the host's marks have that Zed
  as used last, which takes up to a minute after the Zed last told the
  host. Since later on 2026-11-19 the Zed that left an alert gives it 3
  minutes after the other one's last use when nobody looked at the
  session and it took no further turn (`alert-taken-back`, then `alert`),
  which the scenario doesn't wait for; it was not run with that change.
  With `--base` it only prints what the two Zeds did in the first
  two turns (the build before 2026-11-19: both alert both times, the
  second with a pop-up while the first is in use).
* A GUI test of a Mac's installed Zed is use of that Mac: the keys and
  clicks it sends count as yours, and the Mac you are at then leaves the
  alerts of the hosts' sessions to the Mac under test, while the test
  runs and for 3 minutes after (known gap 48).
* The rows' menus end to end: `Slot.menu_pick(x, y, nth)` in
  `~/e2e-sb/scenarios/e2e.py` right-clicks there and picks the menu's nth
  entry with Home, Down and Enter (Home first, as the entry under the
  pointer can be the selected one when the menu opens). Since 2026-11-13
  `marks_follow_the_host` pins that way, and `forks_nest_on_both` and
  `fork_from_row` fork that way; `FIRST_ROW_PLUS` is the header's last
  button, where Close Project was.
* How long a new session takes: `~/e2e-sb/scenarios/newlat.py <slot>
  [rounds] [--with-tab] [--rest MS]` moves the pointer onto the first
  project's "+", rests there and clicks, and prints from the usage record
  when the tab was there, when it first printed, when Claude's input row
  showed and when the row was linked. `--with-tab` keeps a Claude tab with
  a message open, as a project you work in has: the new tab takes its
  size, and Claude's background service keeps a spare process, without
  which every start takes 0.2 s longer. `ready_scenarios.py --slots <n>`
  (since 2026-11-13, in `~/e2e-sb/ec2/regress.sh`) covers the session
  started ahead: taken by the click, ended at its limit, not started
  twice. On this machine: `cases.py <slot> new-rest` and `new-norest` of
  `~/e2e-sb/lab-20261119/lab-clicks`, after `setup.py <slot> local`,
  click "+" with the real pointer and tell from the recording and the
  usage record when Claude's screen showed.
* Reads under churn: `~/e2e-sb/scenarios/churn.py <slot>` starts four
  sessions on the host, appends to their transcripts ten times a second
  for ten seconds and counts the sidebar's reads of transcript ends and of
  the running list in Zed's log.
* Unit and click tests: on the devbox, `script/test-claude-sidebar`
  (extra arguments go to `cargo test`, such as `-p terminal_view` or
  `-- <name>`). It runs `cargo test -p claude_sidebar -p claude_sessions`
  at low priority with 4 jobs, as the user edits this tree over SSH, puts
  `/usr/bin` first on `PATH` (`~/.local/bin/cc` shadows the C compiler),
  sets `TMUX` so test shells stay out of the user's tmux server (the
  devbox's `~/.zshrc` joins tmux in a Zed terminal outside it), and fails
  when the user's tmux server changed meanwhile. The tests of this crate
  also set `TMUX` themselves (`isolate_data_dir`), for a plain `cargo test`.
  And they run in a home of their own (`use_a_home_of_its_own`, set before
  the first test starts, with an empty `.zshrc`, and removed at the end):
  the sidebar lists this machine's sessions and kept terminals from `$HOME`
  and writes its records there, so with the real home 20 click tests found
  a real session's row in their lists on the devbox, and the tests left
  files in the real `~/.cache/zed-term` (2026-11-26). The tests of the
  scripts take `ZED_CLAUDE_LAUNCH` out of what the script gets, which a
  test run from a Claude session of the sidebar has in its environment.
* The click tests (`tests::clicks` in `claude_sidebar.rs`) connect a real
  sidebar to a mock SSH host whose `ssh` stand-in records what each tab runs
  and can change the tab title or drop the connection. The stand-in does not
  run the attach script. Use them for any change to clicks, links or tabs on
  SSH hosts. A project of a folder on this machine joins the test's window
  with `local_project`; the tab of a Claude session there runs the stand-in
  as its `sh` once the test puts a copy of it under that name first on the
  PATH the terminals get
  (`test_a_tab_of_this_machine_runs_the_attach_script_as_its_program`).
* What the list costs: `perf_busy_day`, a click test that is left out of
  the normal run and prints times (`cargo test -p claude_sidebar --profile
  release-local -- --ignored --nocapture perf_`). It lists 15 projects of
  the host with 40 sessions each, 16 of them running and 8 of those
  working, shows only the running ones as the app does, and times: the
  rows' draws in one second of the animations, a change in the store with
  all the sidebar does after it, a rebuild, a draw, the first letter of a
  search, a search that finds sessions by their messages, a search for a
  project's name (rebuild, and draw of the rows found), the pointer moving
  to the next row, and a frame for something else in the window with the
  sidebar open and closed. Since 2026-11-18 its sessions keep what the
  sessions of this machine keep of their conversations, in the sizes of
  the 269 transcripts last used on the devbox that day (a tenth with 100
  messages of 1 KB, a fifth with 22, the others with 2, and a reply of
  4 KB each), the sessions start to work one after the other, and the
  rows' view counts its draws for tests (`SessionRows::draws`). Before, the
  sessions kept nearly nothing and all 600 were listed, so the test showed
  1.7 ms for a draw and nothing of what the copies of a session, the
  animations and a search's rows cost. It also prints what of a draw is
  the sidebar's own work on the rows (`render_entry` for each row); the
  numbers of 2026-11-18 are in [The list](#the-list).
* `remote.rs` tests run the host scripts for worktrees and the prompt search
  (`test_host_scripts_on_worktrees`, `test_search_prompts_script`) with a
  temporary home folder. The search window: `search_window.rs` tests check
  the order and the limits of its groups and where a line is cut; the
  `test_the_search_window_…` tests open it in a test window, pick a project
  and a session, search transcripts written for the test with an SSH host whose
  answer comes when the test says (`HOST_SEARCH_ANSWER`), check that no row
  moves when a machine answers later and that the panel ends under its
  bottom row;
  `claude_index` has the tests of the index and its search (what counts
  as a message, a transcript that grew, got shorter, was replaced or is
  gone, a last line that isn't whole, a very long line, two searches at
  once, a search given up), and the `remote.rs` test
  `test_the_search_of_this_machine_answers_as_the_script_does` runs the
  script and the index over the same files; `~/e2e-sb/scenarios/search_scenarios.py` (since 2026-11-22) runs
  it in a slot with the real Claude Code: the key from a box, a terminal,
  the list and an editor, a project's name and Enter, a word only Claude said and a
  stopped session, the click on the empty box and Escape, "Search in
  Project" in the sidebar's box, a project's name that several sessions'
  messages have, a session of this machine found by a word of Claude's,
  two machines of which the host answers later (with the index files the
  host's `zed-term` and Zed leave), and a long title whose match is far
  in. What the index costs was measured with
  `zed-term index` and `zed-term search` on the build instance, the file
  cache dropped with `echo 3 > /proc/sys/vm/drop_caches`; the scripts
  (`gen9.py`, `index_time.sh`) were in the task's temporary folder. `tests::attach_script` runs `attach.sh` on Linux
  with stand-ins for `claude` and `tmux`, through each of its branches.
* What a host script costs: `started_programs` in the `remote.rs` tests runs
  a script with stand-ins first in the `PATH` that note each start of the
  programs named and go on to the real ones, so a test can tell that a
  script starts the same programs for 2 sessions as for 12
  (`test_host_scripts_start_no_program_for_each_session`; the `terminal.rs`
  test does the same for `ps`). The times and process counts of the host
  scripts in this document were measured on the devbox on 2026-11-18 with
  the script text taken from the source, filled in for every transcript a
  real folder has (for `READ_SH` a copy that removes no record): the time
  of a run, and the processes started meanwhile on the whole machine, from
  `/proc/stat`, so a busy machine adds some. The scripts that did this were
  in the task's temporary folder and are not in the repository.
* What a window costs a host at a size: the scripts of the scale
  measurements of 2026-11-18 and 2026-11-19 (`setup_scale.py <slot>
  <scale>` builds 15 SSH projects, 5 local ones, 20 running sessions, 10 of
  them with a tab, and 300 earlier sessions, times the scale;
  `two_windows.py` opens the same projects in a second window;
  `measure_cpu.py <slot> <name> <seconds>` counts the processes by kind,
  the sidebar's reads in Zed's log and, with a kernel trace, every command
  started over ssh with its CPU time; `reconnect.py <slot> <seconds>
  <outage>` cuts the shared connection, keeps the host unreachable for the
  outage, and tells how many adapters start and when each folder is
  listed; `search_rows.py` times the rows of a prompt search) were in the
  task's temporary folder and on the test instance, on top of the harness
  in `~/e2e-sb`, and are not in the repository.
* Terminals: `terminal.rs` tests parse the records and run `READ_SH` on a
  process here; `terminal_driver.rs` tests run the stop script;
  `test_a_terminal_goes_first_under_its_project` checks the rows.
  `~/e2e-sb/scenarios/terminal_scenarios.py` (`terminal_remote`,
  `terminal_local`) runs them in a slot: tmux, scrollback, a dropped
  connection, a closed tab, `open`, Stop with its question.
  `~/e2e-sb/scenarios/panel_scenarios.py` (since 2026-11-13) covers the
  terminals of Zed's terminal panel: `empty_project` (a window without a
  folder gets a terminal under "~", Ctrl-~ gives a second one, and both
  come back after a quit, with no third), `ssh_project` (the same for an
  SSH project and one terminal) and `machine_fold` (a click on the
  machine's title). The scenarios written before start without the
  panel's terminal, so that their first session is on the first row: the
  harness stops it after a fresh start (`scenarios.drop_panel_terminal`).
* pi: `pi_driver.rs` tests run the host scripts (finding pi and installing
  the extension, running files of ended pis, listing a folder, the inbox)
  and `attach_pi.sh again` with stand-ins for pi and `zed-term`, with a
  temporary home; `pi.rs` tests parse session and running files;
  `each_agent_is_read_apart_on_a_host` and
  `test_a_new_claude_tab_does_not_take_a_pi_session` guard Claude's
  behavior. `~/e2e-sb/scenarios/pi_scenarios.py` runs real pi in a slot
  against the fake API (`pi_remote`, `pi_local`).
* End to end GUI tests run on the devbox with the tools in `~/e2e-sb/bin`
  (`slot.py`, `x.sh`, `sessions.py`, `ptyrun.py`; `slot.py` without
  arguments explains them). Each slot has its own Xvfb display, a debug Zed
  with its own data dir, fake homes for the client and for the SSH side (the
  devbox reached as `ubuntu@127.0.0.1` with a temporary key whose forced
  command sets the home), its own tmux server and Claude config, and project
  folders under `/tmp/e2e-sb`. Nothing reaches the user's real `~/.claude`,
  tmux server or Zed remote server. `slot.py cleanup N` removes a slot's key
  from `authorized_keys`. The run of 2026-10-15 is in
  `~/e2e-sb/results/results-20261015.md` (84 cases: 68 as documented, 8
  differing from the document of that morning, 8 known gaps confirmed); the
  re-runs of the affected cases after each round of fixes are next to it
  (`retest*-raw-20261015.json`, `retest*-compact.txt`). A release build in
  the slots needs the remote server linked under the release version's
  name in the SSH side's `~/.zed_server`, as it otherwise downloads Zed's
  official server; `slot.py` makes that link when the server it is given
  is a release build.
* Scripted scenarios on Linux run in those slots: `~/e2e-sb/scenarios`
  (`run.py` runs them across slots in parallel, `scenarios.py` has the
  scenarios, `e2e.py` drives a slot) with a fake Anthropic API in
  `~/e2e-sb/fake-api`. `run.py` prints the Claude Code version it ran with
  and writes it into `summary.txt`, as the sidebar and the box depend on
  Claude Code's screens and files; run the scenarios after each update of
  Claude Code. `summary.txt` also has each scenario's reads of the host
  by kind (`Slot.host_reads`, see "Timing" under "SSH hosts"), to compare
  with the run of the build before; `one_reader_per_host` sends 5 messages
  with one project on the host and 5 with four (four windows of the
  folder), and fails when the transcript ends are read more than 3 times
  more often, or the running list more than once every 5 seconds plus 4
  times a message. They read Zed's log at debug level
  (`RUST_LOG=claude_sidebar=debug`), where the message box logs what it
  sends ("claude tab … box sends …"), what its bottom row says ("claude tab
  … box says …"), each link the sidebar makes or drops (see "How a row
  finds its tab"), when it gives the keys to the terminal ("claude tab …
  box gives the keys to the terminal") and each terminal size it sees
  ("claude tab … has …"), and the sidebar logs how a new tab got its size
  ("sizing tab …").
* Projects that load behind after a start (2026-11-19):
  `preload_scenarios.py [--slots 1] [--size small|owner] [--rounds N]
  [--expect all|front]`, to live in `~/e2e-sb/scenarios` (written in the
  job's work folder, `perf/work/r4-preload/`, and run on a test instance).
  `tabs_back_without_a_click` builds one window with projects on the
  slot's SSH host and on this machine and a tab for each session (`owner`:
  8 SSH projects and 3 local ones with 37 tabs, the Mac mini's start of
  2026-11-19), quits Zed and starts it, types 62 characters while the
  projects load, and checks that every saved tab is back without a click,
  that the window's project, each pane's tab in front and the running
  sessions are those from before the quit, that the typed text is in the
  box of the tab that was in front, and that `zed claude open` of a
  session in a project that was behind opens no tab. It writes for each
  round when the tabs were back (the usage record's `tab-linked`), the
  loads (`project-loaded-behind`), the CPU time and memory of Zed, of its
  servers on the host and of its `ssh` clients 60 s after the start, and
  the time from `zed claude open` to the last change of the terminal area
  on screen (`lab.py` of the click measurements, 60 frames a second).
  `--expect front` is for a build before the change, which it only
  measures, and `--zed <binary>` runs another build in the slot. Before
  each quit it opens every session that has no tab, and after the start
  it clicks into the box before it types (see the known gaps). On
  2026-11-19 it passed 5 of 5 rounds at the owner's size and 2 of 2 at
  the small one; with the build before, 4 of 37 tabs were back. The
  numbers and pictures of those runs are in the job's work folder
  (`owner-before`, `owner-after`). A run needs `python3-numpy` and
  `python3-pil` on the instance for the recordings.
* Projects that open anew behind once their servers are gone
  (2026-11-19): `reboot_scenarios.py [--slots 1] [--size small|owner]
  [--rounds N] [--expect all|front] [--kill all|behind]`, to live next to
  `preload_scenarios.py`, whose window it builds (written in the job's
  work folder, `perf/work/fix-r5-preload/`, and run on a test instance).
  `projects_open_anew_after_the_servers_end` kills Zed's servers on the
  slot's host while Zed stays open, which is what a reboot of the host
  looks like to Zed; the sessions keep running, as after the boot script
  started them again. With `--kill all` the project in front opens anew
  by itself, and the scenario types 62 characters once its tabs are back;
  with `--kill behind` only the servers of the projects behind end (the
  ones named `setup-…`, as the sidebar opened those projects over a
  connection that ran), and it types from that moment on, while they open
  anew. It checks that each project on the host that was behind opened
  anew without a click (`project-loaded-behind` with `anew` and no
  error), that every tab on the host is linked again, that the host has
  as many servers as before and none of the killed ones, that the
  window's project and the tab in front are the ones from before, that
  the typed text is in the front tab's box, that the running sessions
  are the same, and that `zed claude open` of a session in a project that
  was behind opens no tab; a screenshot shows whether a dialog is up.
  `--expect front` is for a build before the change, which it only
  measures. On 2026-11-19 at the small size (3 projects on the host and 2
  on this machine, 2 tabs each) it passed 2 of 2 rounds with each
  `--kill`. With `all`, the project in front had its tabs back 3.0 s
  after the servers ended, the two projects behind opened anew 2.7 to
  3.1 s after they ended (78 to 161 ms each), and the last tab was
  linked after 2.9 and 5.0 s. With `behind`, they opened anew 0.4 to 0.9 s after their
  servers ended (52 to 137 ms each), both while the keys were typed, and
  all 62 characters were in the box. A click on a session of a project
  that was behind then showed its tab after 32 to 47 ms. With the build
  before, the two projects behind stayed as they were (no load in 41 s),
  and the click opened the project anew first: 197 ms to the last change
  of the terminal area for the first, and the second `zed claude open`
  ended with its time limit (the last point of known gap 63). The numbers
  and pictures are in the job's work folder (`reboot-before`,
  `reboot-after`, `reboot-after-behind`). Not covered: a host that really
  restarts, where the sessions end too and `open <id> back` starts them
  again (`killed_while_away` has that for the project in front), a host
  that needs a password, and a Mac.
* The unit tests in `claude_sidebar.rs` run at the same time in one
  process and share one data folder, with `claude_sidebar.json` in it, and
  one mock `claude` on the PATH, which lists as running what the test
  that holds its file says (`host_runs`). The folder is named after the
  process id and stays in the temporary folder, so a later run of a
  process with the same id finds the files of this one. So a test gives the sessions it
  opens ids no other test uses, what it asserts about its own tab it
  reads from the usage record, which each test thread has for itself
  (`asked_for_folder`; for some hours of 2026-11-19 two tests read which
  folders the host was asked about from a file the mock appended to for
  all of them), and a sidebar in a test doesn't load the
  tabs to reopen that another test saved (`SharedState::global`, since
  2026-11-18): such a tab waited there as one from last time, and a tab of
  the same session that a click queued counted as queued before and wasn't
  taken back, so `test_clicks_while_the_connection_is_down` failed in 2 of
  7 runs once two tests ran before it, and in none of about 190 after.
  On 2026-11-21 the suite failed in 4 of 20 runs with the default
  threads, and in 32 of 40 with four suites at once, a different test of
  `tests::clicks` each time, and in none of 20 and 1 of 40 after these
  (the one left is `a_session_started_ahead_ends_at_its_limit_unless_taken`,
  whose script has a limit of one second by the machine's clock):
  three pairs of tests shared a job, the first eight characters of a
  session's id, in the mock's files (`claude-calls`, `attach-clients-<job>`),
  so the stop of one showed in the other; a test whose own reads of the
  host count made its sidebar before it took the host's answers
  (`host_runs`), and a read in between brought another test's list, so
  such a test takes them first; a test that counts what happens in a
  second of the test's clock ends the window's reads of the host first
  (`stop_reading`), as the commands a read runs end by the machine's
  clock and what they bring draws the rows again; a click that is to
  stay opening waits for another open of its folder
  (`folder_opens`), which goes by the test's clock, where opening the
  folder itself goes on by the machine's; and a test in which the host
  lists a session after its stop gives it a list the mock's `claude
  stop` leaves in place (`host_keeps`, `HostAnswers::now_runs`), where a
  thread wrote the list back and a read in between found none.
  The mock host has one server, so a second project of it can't open in
  a unit test: what happens when the sidebar asks Zed for one goes by
  the machine's clock (it timed out, joined the window halfway or
  panicked in the server, in 5 of 20 runs of the suite). A test of a
  click that opens a folder of the host therefore holds the open
  (`held_opens`, in tests only: `open_remote_folder_with` notes the
  host, the folder and whether it is to open behind, and waits) and ends
  it itself with a project or an error. Such a test checks what the
  sidebar asks for and what it does with the answer: the row's words,
  which project is in front, where the keys are, that no terminal ran a
  command. That Zed opens the project, starts its server alone on the
  host and leaves the keys in the list is checked only in a real Zed
  (`a_session_typed_elsewhere_opens_its_project`,
  `typing_goes_on_while_a_project_opens`), and so is the script that
  asks the host whether a folder is its home folder or gone, which the
  mock answers by the folder's name. A test of
  a session on this machine adds its project with
  `MultiWorkspace::test_add_workspace`, which writes nothing to the
  workspace database the tests share
  (`test_a_click_shows_a_preview_from_last_time_that_waits_to_be_drawn`).
