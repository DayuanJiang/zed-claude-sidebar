use gpui::{
    ClickEvent, DismissEvent, Entity, EventEmitter, FocusHandle, Focusable, Render, Task,
    WeakEntity,
};
use project::project_settings::ProjectSettings;
use remote::RemoteConnectionOptions;
use settings::Settings;
use std::{path::PathBuf, time::Duration};
use ui::{ElevationIndex, Modal, ModalFooter, ModalHeader, Section, prelude::*};
use util::ResultExt as _;
use workspace::{
    ModalView, MultiWorkspace, OpenOptions, RemovalIntent, Workspace,
    notifications::DetachAndPromptErr,
};

use crate::open_remote_project;

enum Host {
    CollabGuestProject,
    RemoteServerProject(RemoteConnectionOptions, bool),
}

pub struct DisconnectedOverlay {
    workspace: WeakEntity<Workspace>,
    host: Host,
    focus_handle: FocusHandle,
    finished: bool,
    _reconnect_when_back: Option<Task<()>>,
}

impl EventEmitter<DismissEvent> for DisconnectedOverlay {}
impl Focusable for DisconnectedOverlay {
    fn focus_handle(&self, _cx: &gpui::App) -> gpui::FocusHandle {
        self.focus_handle.clone()
    }
}
impl ModalView for DisconnectedOverlay {
    fn on_before_dismiss(
        &mut self,
        _window: &mut Window,
        _: &mut Context<Self>,
    ) -> workspace::DismissDecision {
        workspace::DismissDecision::Dismiss(self.finished)
    }
    fn fade_out_background(&self) -> bool {
        true
    }
}

impl DisconnectedOverlay {
    pub fn register(
        workspace: &mut Workspace,
        window: Option<&mut Window>,
        cx: &mut Context<Workspace>,
    ) {
        let Some(window) = window else {
            return;
        };
        cx.subscribe_in(
            workspace.project(),
            window,
            |workspace, project, event, window, cx| {
                if !matches!(
                    event,
                    project::Event::DisconnectedFromHost
                        | project::Event::DisconnectedFromRemote { .. }
                ) {
                    return;
                }
                let handle = cx.entity().downgrade();

                let remote_connection_options = project.read(cx).remote_connection_options(cx);
                let host = if let Some(remote_connection_options) = remote_connection_options {
                    Host::RemoteServerProject(
                        remote_connection_options,
                        matches!(
                            event,
                            project::Event::DisconnectedFromRemote {
                                server_not_running: true
                            }
                        ),
                    )
                } else {
                    Host::CollabGuestProject
                };

                // A project in the back of the window gets its overlay too,
                // but the keys stay where you type, in the project in front.
                let keys = window.focused(cx);
                let this_workspace = cx.entity_id();
                workspace.toggle_modal(window, cx, |window, cx| {
                    let mut overlay = DisconnectedOverlay {
                        finished: false,
                        workspace: handle,
                        host,
                        focus_handle: cx.focus_handle(),
                        _reconnect_when_back: None,
                    };
                    overlay._reconnect_when_back = overlay.reconnect_when_back(window, cx);
                    overlay
                });
                // The modal takes the focus once the window updated; this
                // goes after.
                if let Some(keys) = keys {
                    window.defer(cx, move |window, cx| {
                        let in_back = window
                            .root::<MultiWorkspace>()
                            .flatten()
                            .is_some_and(|multi_workspace| {
                                multi_workspace.read(cx).workspace().entity_id() != this_workspace
                            });
                        if in_back {
                            window.focus(&keys, cx);
                        }
                    });
                }
            },
        )
        .detach();
    }

    /// Ends the overlay `workspace` shows, as its Reconnect does before it
    /// opens the project anew: another open doing that, as the Claude
    /// sidebar's, couldn't show its connection prompt over it. Tells whether
    /// the overlay was for a server that exited, none without an overlay.
    pub(crate) fn dismiss_for_reopen(workspace: &Entity<Workspace>, cx: &mut App) -> Option<bool> {
        let overlay = workspace.read(cx).active_modal::<DisconnectedOverlay>(cx)?;
        Some(overlay.update(cx, |overlay, cx| {
            overlay.finished = true;
            cx.emit(DismissEvent);
            matches!(overlay.host, Host::RemoteServerProject(_, true))
        }))
    }

    /// Shows the overlay of `workspace` again after an open that took its
    /// place gave up, as on Cancel, while its connection is still gone, so
    /// that its Reconnect button is there. It doesn't reopen by itself then,
    /// as you just cancelled that. When another project is in front, the
    /// keys go back to it (`keys_to`), as the overlay of a project in the
    /// back would take them from the one you see.
    pub(crate) fn show_again(
        workspace: &Entity<Workspace>,
        server_not_running: bool,
        keys_to: Option<FocusHandle>,
        window: &mut Window,
        cx: &mut App,
    ) {
        workspace.update(cx, |workspace, cx| {
            let project = workspace.project().read(cx);
            if project.remote_connection_state(cx) != Some(remote::ConnectionState::Disconnected) {
                return;
            }
            let Some(options) = project.remote_connection_options(cx) else {
                return;
            };
            let handle = cx.entity().downgrade();
            workspace.toggle_modal(window, cx, |_, cx| DisconnectedOverlay {
                finished: false,
                workspace: handle,
                host: Host::RemoteServerProject(options, server_not_running),
                focus_handle: cx.focus_handle(),
                _reconnect_when_back: None,
            });
        });
        // The modal takes the focus once the window updated; this goes after.
        if let Some(keys_to) = keys_to {
            window.defer(cx, move |window, cx| window.focus(&keys_to, cx));
        }
    }

    fn handle_reconnect(&mut self, _: &ClickEvent, window: &mut Window, cx: &mut Context<Self>) {
        self.reconnect(window, cx);
    }

    /// When the server has exited, reopens the project as Reconnect does,
    /// once someone is using the computer and this window is in front. A
    /// sleeping laptop wakes for a moment every few minutes with nobody
    /// there, and a server started then would exit again before anyone used
    /// it. Reopening must not lose unsaved changes.
    fn reconnect_when_back(&self, window: &mut Window, cx: &mut Context<Self>) -> Option<Task<()>> {
        if !matches!(self.host, Host::RemoteServerProject(_, true)) {
            return None;
        }
        Some(cx.spawn_in(window, async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(2)).await;
                // The window holds other projects too, and reopening this one
                // would switch away from the one you work in.
                let Ok(ready) = this.update_in(cx, |this, window, cx| {
                    window.is_window_active()
                        && this.is_active_workspace(window, cx)
                        && user_is_present()
                        && this.keeps_unsaved_changes(cx)
                }) else {
                    return;
                };
                if ready {
                    break;
                }
            }
            this.update_in(cx, |this, window, cx| {
                log::info!("reopening the remote project, as its server has exited");
                this.reconnect(window, cx);
            })
            .log_err();
        }))
    }

    fn is_active_workspace(&self, window: &Window, cx: &App) -> bool {
        window
            .root::<MultiWorkspace>()
            .flatten()
            .is_some_and(|multi_workspace| {
                multi_workspace.read(cx).workspace().entity_id() == self.workspace.entity_id()
            })
    }

    fn keeps_unsaved_changes(&self, cx: &App) -> bool {
        ProjectSettings::get_global(cx)
            .session
            .restore_unsaved_buffers
            || self.workspace.upgrade().is_some_and(|workspace| {
                !workspace.read(cx).items(cx).any(|item| item.is_dirty(cx))
            })
    }

    pub(crate) fn reconnect(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.finished = true;
        cx.emit(DismissEvent);

        if let Host::RemoteServerProject(remote_connection_options, server_not_running) =
            &self.host
        {
            self.reconnect_to_remote_project(
                remote_connection_options.clone(),
                *server_not_running,
                window,
                cx,
            );
        }
    }

    fn reconnect_to_remote_project(
        &self,
        connection_options: RemoteConnectionOptions,
        server_not_running: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };

        let Some(window_handle) = window.window_handle().downcast::<MultiWorkspace>() else {
            return;
        };

        let app_state = workspace.read(cx).app_state().clone();
        let paths: Vec<PathBuf> = workspace
            .read(cx)
            .root_paths(cx)
            .iter()
            .map(|path| path.to_path_buf())
            .collect();
        let old_paths = paths.clone();

        let old_workspace = workspace.downgrade();
        // The project opens again with this window's saved workspace, not
        // another window's of the same folder.
        let saved_workspace = workspace.read(cx).database_id();
        // Unsaved changes stay in the old project when they wouldn't be
        // restored, and so does the project when no new one opens, as when
        // the connection prompt is cancelled.
        let keeps_unsaved_changes = self.keeps_unsaved_changes(cx);
        // This window is being updated, so it is read through `window`.
        let workspaces_before: Vec<_> = window
            .root::<MultiWorkspace>()
            .flatten()
            .map(|multi_workspace| {
                multi_workspace
                    .read(cx)
                    .workspaces()
                    .map(|workspace| workspace.entity_id())
                    .collect()
            })
            .unwrap_or_default();
        cx.spawn_in(window, async move |_, cx| {
            let opened = open_remote_project(
                connection_options,
                paths,
                app_state,
                OpenOptions {
                    requesting_window: Some(window_handle),
                    workspace_id: saved_workspace,
                    ..Default::default()
                },
                cx,
            )
            .await;
            // The project opens again as a new workspace in this window, so
            // the one whose server has gone would stay next to it. When none
            // opened, as on Cancel, the old one gets its overlay back, with
            // its Reconnect button, as after the Claude sidebar's open.
            let removed = window_handle.update(cx, |multi_workspace, window, cx| {
                let old_workspace = old_workspace.upgrade()?;
                // `open_remote_project` may have removed it already.
                if !multi_workspace
                    .workspaces()
                    .any(|workspace| *workspace == old_workspace)
                {
                    return None;
                }
                let reopened = multi_workspace.workspaces().any(|workspace| {
                    !workspaces_before.contains(&workspace.entity_id())
                        && workspace
                            .read(cx)
                            .root_paths(cx)
                            .iter()
                            .map(|path| path.to_path_buf())
                            .eq(old_paths.iter().cloned())
                });
                if !reopened
                    && !crate::remote_connections::is_being_reopened(&old_workspace, cx)
                    && old_workspace
                        .read(cx)
                        .active_modal::<DisconnectedOverlay>(cx)
                        .is_none()
                {
                    let in_front = multi_workspace.workspace().clone();
                    // What has the keys now, as the Claude box you type in,
                    // not the project's center pane.
                    let keys_to = (in_front != old_workspace).then(|| {
                        window
                            .focused(cx)
                            .unwrap_or_else(|| in_front.read(cx).focus_handle(cx))
                    });
                    Self::show_again(&old_workspace, server_not_running, keys_to, window, cx);
                }
                (reopened && keeps_unsaved_changes).then(|| {
                    multi_workspace.remove([old_workspace], RemovalIntent::KeepProject, window, cx)
                })
            })?;
            opened?;
            if let Some(removed) = removed {
                removed.await?;
            }
            Ok(())
        })
        .detach_and_prompt_err("Failed to reconnect", window, cx, |_, _, _| None);
    }

    fn cancel(&mut self, _: &menu::Cancel, _: &mut Window, cx: &mut Context<Self>) {
        self.finished = true;
        cx.emit(DismissEvent)
    }
}

/// Whether someone used the keyboard, mouse or trackpad in the last minute.
pub fn user_is_present() -> bool {
    seconds_since_input().is_none_or(|idle_seconds| idle_seconds < 60.)
}

/// How long ago someone used the keyboard, mouse or trackpad of this
/// machine; unknown where the system doesn't tell.
// Tests, also of the crates that use this, don't depend on the Mac's idle
// time.
#[cfg(all(target_os = "macos", not(test), not(feature = "test-support")))]
pub fn seconds_since_input() -> Option<f64> {
    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGEventSourceSecondsSinceLastEventType(state: i32, event_type: u32) -> f64;
    }
    const COMBINED_SESSION_STATE: i32 = 0;
    const ANY_INPUT_EVENT: u32 = u32::MAX;
    // SAFETY: a query that takes and returns plain numbers.
    Some(unsafe { CGEventSourceSecondsSinceLastEventType(COMBINED_SESSION_STATE, ANY_INPUT_EVENT) })
}

#[cfg(any(not(target_os = "macos"), test, feature = "test-support"))]
pub fn seconds_since_input() -> Option<f64> {
    None
}

impl Render for DisconnectedOverlay {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let can_reconnect = matches!(self.host, Host::RemoteServerProject(..));

        let message = match &self.host {
            Host::CollabGuestProject => {
                "Your connection to the remote project has been lost.".to_string()
            }
            Host::RemoteServerProject(options, server_not_running) => {
                let autosave = if ProjectSettings::get_global(cx)
                    .session
                    .restore_unsaved_buffers
                {
                    "\nUnsaved changes are stored locally."
                } else {
                    ""
                };
                let reason = if *server_not_running {
                    "process exiting unexpectedly"
                } else {
                    "not responding"
                };
                format!(
                    "Your connection to {} has been lost due to the server {reason}.{autosave}",
                    options.display_name(),
                )
            }
        };

        div()
            .track_focus(&self.focus_handle(cx))
            .elevation_3(cx)
            .on_action(cx.listener(Self::cancel))
            .occlude()
            .w(rems(24.))
            .max_h(rems(40.))
            .child(
                Modal::new("disconnected", None)
                    .header(
                        ModalHeader::new()
                            .show_dismiss_button(true)
                            .child(Headline::new("Disconnected").size(HeadlineSize::Small)),
                    )
                    .section(Section::new().child(Label::new(message)))
                    .footer(
                        ModalFooter::new().end_slot(
                            h_flex()
                                .gap_2()
                                .child(
                                    Button::new("close-window", "Close Window")
                                        .style(ButtonStyle::Filled)
                                        .layer(ElevationIndex::ModalSurface)
                                        .on_click(cx.listener(move |_, _, window, _| {
                                            window.remove_window();
                                        })),
                                )
                                .when(can_reconnect, |el| {
                                    el.child(
                                        Button::new("reconnect", "Reconnect")
                                            .style(ButtonStyle::Filled)
                                            .layer(ElevationIndex::ModalSurface)
                                            .start_icon(Icon::new(IconName::ArrowCircle))
                                            .on_click(cx.listener(Self::handle_reconnect)),
                                    )
                                }),
                        ),
                    ),
            )
    }
}
