//! The coding agents the sidebar knows, and the terminals it starts, and
//! what differs between them on the data side. Shared code asks these functions, or checks what they
//! return, and never matches on the agent itself; this file and
//! `agent_driver.rs` in the sidebar crate are the only places that do, so
//! the compiler lists everything a new agent has to provide.

use crate::{ClaudeSession, LiveSession, LocalScans, pi, terminal};
use collections::HashMap;
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Agent {
    #[default]
    Claude,
    Pi,
    /// A shell the sidebar started, see [`terminal`].
    Terminal,
}

/// How the message box under a tab hands a message to the agent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Channel {
    /// Pasted into the agent's own input row, which the box reads off the
    /// screen (Claude Code).
    Screen,
    /// Through a file the agent's extension picks up (pi).
    Extension,
}

impl Agent {
    /// In the order of their entries in a project's right-click menu.
    pub const ALL: [Agent; 3] = [Agent::Claude, Agent::Terminal, Agent::Pi];

    /// The agent named `name`, as `zed claude new --agent` takes it.
    pub fn from_name(name: &str) -> Option<Agent> {
        Agent::ALL
            .into_iter()
            .find(|agent| agent.label().eq_ignore_ascii_case(name))
    }

    /// The agent's name as the sidebar shows it.
    pub fn label(self) -> &'static str {
        match self {
            Agent::Claude => "Claude",
            Agent::Pi => "pi",
            Agent::Terminal => "terminal",
        }
    }

    /// The name of a new session's tab, before it has a title.
    pub fn new_tab_label(self) -> &'static str {
        match self {
            Agent::Claude | Agent::Pi => "New session",
            Agent::Terminal => "Terminal",
        }
    }

    /// The tooltip of the button that starts one.
    pub fn new_tooltip(self) -> &'static str {
        match self {
            Agent::Claude => "New Claude Session",
            Agent::Pi => "New pi Session",
            Agent::Terminal => "New Terminal",
        }
    }

    /// What a row shows right before the session's title. Claude's rows show
    /// nothing, so the list looks as it did before there were other agents.
    pub fn row_mark(self) -> Option<&'static str> {
        match self {
            Agent::Claude => None,
            Agent::Pi => Some("π"),
            Agent::Terminal => Some(">_"),
        }
    }

    /// Whether the sidebar runs this agent on a Windows host.
    pub fn on_windows(self) -> bool {
        match self {
            Agent::Claude => true,
            Agent::Pi | Agent::Terminal => false,
        }
    }

    /// Whether `id` can go into a command line that starts the agent. On
    /// this machine the command is typed into a shell, so only ids made of
    /// safe characters do.
    pub fn valid_id(self, id: &str) -> bool {
        match self {
            Agent::Claude => {
                id.len() >= 8
                    && id
                        .chars()
                        .all(|char| char.is_ascii_hexdigit() || char == '-')
            }
            Agent::Pi => pi::valid_id(id),
            Agent::Terminal => terminal::valid_id(id),
        }
    }

    /// A local session that doesn't run shows its transcript first when you
    /// click it.
    pub fn has_preview(self) -> bool {
        match self {
            Agent::Claude => true,
            Agent::Pi | Agent::Terminal => false,
        }
    }

    /// The message box shows a permission mode chip.
    pub fn has_modes(self) -> bool {
        match self {
            Agent::Claude => true,
            Agent::Pi | Agent::Terminal => false,
        }
    }

    /// The message box shows a thinking level chip.
    pub fn has_thinking(self) -> bool {
        match self {
            Agent::Claude | Agent::Terminal => false,
            Agent::Pi => true,
        }
    }

    /// Its tabs get the sidebar's message box; you type into a terminal
    /// itself.
    pub fn has_box(self) -> bool {
        match self {
            Agent::Claude | Agent::Pi => true,
            Agent::Terminal => false,
        }
    }

    /// A session of it can be forked into a new one.
    pub fn can_fork(self) -> bool {
        match self {
            Agent::Claude | Agent::Pi => true,
            Agent::Terminal => false,
        }
    }

    /// Its rows come first under their project, in the order they started,
    /// so that they stay in place: terminals, which run for long.
    pub fn rows_first(self) -> bool {
        match self {
            Agent::Claude | Agent::Pi => false,
            Agent::Terminal => true,
        }
    }

    /// What runs on an SSH host is read apart from Claude's sessions, by
    /// the host's reader (`watch_other_agents` in the sidebar).
    pub fn reads_running_apart(self) -> bool {
        match self {
            Agent::Claude => false,
            Agent::Pi | Agent::Terminal => true,
        }
    }

    /// What Stop asks you about when the session runs a command
    /// ([`LiveSession::running_command`]).
    pub fn stop_note_for_command(self) -> &'static str {
        match self {
            Agent::Claude | Agent::Pi => {
                "A command Claude started in the background is still running, and stopping the session ends it. The conversation is saved, so you can resume it later."
            }
            Agent::Terminal => "A command runs in this terminal, and stopping the terminal ends it.",
        }
    }

    /// Its tabs are told apart by their title and foreground program, as
    /// `attach.sh` and Claude Code title them.
    pub fn names_tabs_by_title(self) -> bool {
        match self {
            Agent::Claude => true,
            Agent::Pi | Agent::Terminal => false,
        }
    }

    /// The sidebar reads the end of a running session's transcript for its
    /// title, model and last reply.
    pub fn reads_transcript_tails(self) -> bool {
        match self {
            Agent::Claude => true,
            Agent::Pi | Agent::Terminal => false,
        }
    }

    /// After how many failed reads in a row a host's sessions of this agent
    /// stop counting as running. Claude's stay as last read: a failed read
    /// says nothing about what runs, and an empty list would end their
    /// marks.
    pub fn drops_running_after_failures(self) -> Option<u32> {
        match self {
            Agent::Claude => None,
            Agent::Pi | Agent::Terminal => Some(3),
        }
    }

    /// The sidebar checks whether the agent is installed on a machine before
    /// it reads or offers it there; Claude is taken to be everywhere.
    pub fn needs_detection(self) -> bool {
        match self {
            Agent::Claude | Agent::Terminal => false,
            Agent::Pi => true,
        }
    }

    /// A background session has a process of its own whose terminal holds
    /// the session's size, which every tab attached to it shares (a
    /// background Claude session); a pi kept in tmux has tmux's terminal.
    pub fn shares_session_terminal(self) -> bool {
        match self {
            Agent::Claude => true,
            Agent::Pi | Agent::Terminal => false,
        }
    }

    /// The title of a row made from a running session alone, before any
    /// list of earlier sessions has it.
    pub fn live_title(self, id: &str, live: &LiveSession) -> String {
        match self {
            Agent::Claude => crate::claude_live_title(id, live),
            Agent::Pi | Agent::Terminal => live
                .name
                .as_deref()
                .map(crate::one_line_title)
                .unwrap_or_default(),
        }
    }

    /// The name a tab attaches to a running session by, when the sidebar
    /// keeps the agent in a tmux server of its own (pi on an SSH host).
    /// Claude's tabs attach by the session's job, which `attach.sh` finds.
    pub fn attach_name(self, live: &LiveSession) -> Option<String> {
        match self {
            Agent::Claude => None,
            Agent::Pi | Agent::Terminal => live.background.then(|| live.job_id.clone()),
        }
    }

    /// The agent's sessions on this machine, and the ones that run.
    pub fn scan_local(
        self,
        scans: &mut LocalScans,
    ) -> (Vec<ClaudeSession>, HashMap<String, LiveSession>) {
        match self {
            Agent::Claude => crate::scan_claude(scans),
            Agent::Pi => crate::scan_pi(scans),
            Agent::Terminal => (Vec::new(), terminal::scan_local(&mut scans.terminal)),
        }
    }

    /// Only for agents that [`Agent::has_box`].
    pub fn channel(self) -> Channel {
        match self {
            Agent::Claude | Agent::Terminal => Channel::Screen,
            Agent::Pi => Channel::Extension,
        }
    }
}
