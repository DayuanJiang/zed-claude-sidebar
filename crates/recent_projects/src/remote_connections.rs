use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use anyhow::{Context as _, Result};
use askpass::EncryptedPassword;
use editor::Editor;
use futures::{FutureExt as _, channel::oneshot, select};
use gpui::{
    App, AppContext, AsyncApp, Entity, EntityId, Focusable as _, Global, PromptLevel, WeakEntity,
    WindowHandle,
};

use project::{project_settings::ProjectSettings, trusted_worktrees};
use remote::{
    DockerConnectionOptions, Interactive, RemoteConnection, RemoteConnectionOptions,
    SshConnectionOptions,
};
pub use settings::SshConnection;
use settings::{DevContainerConnection, ExtendingVec, RegisterSetting, Settings, WslConnection};
use util::{ResultExt as _, paths::PathWithPosition};
use workspace::{
    AppState, MultiWorkspace, OpenOptions, SerializedWorkspaceLocation, Workspace,
    find_existing_workspace,
};

use crate::disconnected_overlay::DisconnectedOverlay;

pub use remote_connection::{
    RemoteClientDelegate, RemoteConnectionModal, RemoteConnectionPrompt, SshConnectionHeader,
    connect,
};

#[derive(RegisterSetting)]
pub struct RemoteSettings {
    pub ssh_connections: ExtendingVec<SshConnection>,
    pub wsl_connections: ExtendingVec<WslConnection>,
    /// Whether to read ~/.ssh/config for ssh connection sources.
    pub read_ssh_config: bool,
}

impl RemoteSettings {
    pub fn ssh_connections(&self) -> impl Iterator<Item = SshConnection> + use<> {
        self.ssh_connections.clone().0.into_iter()
    }

    pub fn wsl_connections(&self) -> impl Iterator<Item = WslConnection> + use<> {
        self.wsl_connections.clone().0.into_iter()
    }

    pub fn fill_connection_options_from_settings(&self, options: &mut SshConnectionOptions) {
        for conn in self.ssh_connections() {
            if conn.host == options.host.to_string()
                && conn.username == options.username
                && conn.port == options.port
            {
                options.nickname = conn.nickname;
                options.upload_binary_over_ssh = conn.upload_binary_over_ssh.unwrap_or_default();
                options.args = Some(conn.args);
                options.port_forwards = conn.port_forwards;
                break;
            }
        }
    }

    pub fn connection_options_for(
        &self,
        host: String,
        port: Option<u16>,
        username: Option<String>,
    ) -> SshConnectionOptions {
        let mut options = SshConnectionOptions {
            host: host.into(),
            port,
            username,
            ..Default::default()
        };
        self.fill_connection_options_from_settings(&mut options);
        options
    }
}

#[derive(Clone, PartialEq)]
pub enum Connection {
    Ssh(SshConnection),
    Wsl(WslConnection),
    DevContainer(DevContainerConnection),
}

impl From<Connection> for RemoteConnectionOptions {
    fn from(val: Connection) -> Self {
        match val {
            Connection::Ssh(conn) => RemoteConnectionOptions::Ssh(conn.into()),
            Connection::Wsl(conn) => RemoteConnectionOptions::Wsl(conn.into()),
            Connection::DevContainer(conn) => {
                RemoteConnectionOptions::Docker(DockerConnectionOptions {
                    name: conn.name,
                    remote_user: conn.remote_user,
                    container_id: conn.container_id,
                    upload_binary_over_docker_exec: false,
                    use_podman: conn.use_podman,
                    remote_env: conn.remote_env,
                })
            }
        }
    }
}

impl From<SshConnection> for Connection {
    fn from(val: SshConnection) -> Self {
        Connection::Ssh(val)
    }
}

impl From<WslConnection> for Connection {
    fn from(val: WslConnection) -> Self {
        Connection::Wsl(val)
    }
}

impl Settings for RemoteSettings {
    fn from_settings(content: &settings::SettingsContent) -> Self {
        let remote = &content.remote;
        Self {
            ssh_connections: remote.ssh_connections.clone().unwrap_or_default().into(),
            wsl_connections: remote.wsl_connections.clone().unwrap_or_default().into(),
            read_ssh_config: remote.read_ssh_config.unwrap(),
        }
    }
}

/// Projects whose server is gone that an open is opening anew in their
/// window, by Zed's Reconnect or by the Claude sidebar, until the new project
/// opened or the open gave up.
#[derive(Default)]
struct ReopeningWorkspaces(HashSet<EntityId>);

impl Global for ReopeningWorkspaces {}

/// Whether `workspace`, whose server is gone, is being opened anew, so that
/// another open of it doesn't open its folder a second time.
pub fn is_being_reopened(workspace: &Entity<Workspace>, cx: &App) -> bool {
    cx.try_global::<ReopeningWorkspaces>()
        .is_some_and(|reopening| reopening.0.contains(&workspace.entity_id()))
}

/// The projects new windows show while they connect to their host: local
/// ones without a folder, which the open replaces with the host's project or
/// closes with their window.
#[derive(Default)]
struct ConnectingStandIns(HashSet<EntityId>);

impl Global for ConnectingStandIns {}

/// Whether `workspace` is the project a new window shows only until it
/// connected to its host, which is nobody's project to list or to start a
/// terminal for.
pub fn is_connecting_stand_in(workspace: EntityId, cx: &App) -> bool {
    cx.try_global::<ConnectingStandIns>()
        .is_some_and(|stand_ins| stand_ins.0.contains(&workspace))
}

pub async fn open_remote_project(
    connection_options: RemoteConnectionOptions,
    paths: Vec<PathBuf>,
    app_state: Arc<AppState>,
    open_options: workspace::OpenOptions,
    cx: &mut AsyncApp,
) -> Result<WindowHandle<MultiWorkspace>> {
    let mut reopening = ReopenMark {
        workspace: None,
        cx: cx.clone(),
    };
    let result = open_remote_project_noting_reopen(
        connection_options,
        paths,
        app_state,
        open_options,
        &mut reopening.workspace,
        cx,
    )
    .await;
    if let Some(workspace) = reopening.workspace.take() {
        cx.update(|cx| ReopenMark::clear(&workspace, cx));
    }
    result
}

/// The mark of the project whose server is gone that an open opens anew
/// (`ReopeningWorkspaces`), cleared when the open ends, also when it is
/// dropped midway, as with the task that awaited it: else the next open of
/// the project would do nothing.
struct ReopenMark {
    workspace: Option<WeakEntity<Workspace>>,
    cx: AsyncApp,
}

impl ReopenMark {
    fn clear(workspace: &WeakEntity<Workspace>, cx: &mut App) {
        cx.default_global::<ReopeningWorkspaces>()
            .0
            .remove(&workspace.entity_id());
        // One that stays, as the open gave up, keeps its saved workspace.
        workspace
            .update(cx, |workspace, _| workspace.hand_over_saved_workspace(false))
            .ok();
    }
}

impl Drop for ReopenMark {
    fn drop(&mut self) {
        let Some(workspace) = self.workspace.take() else {
            return;
        };
        // The app may be in an update now; the mark goes right after.
        let cx = self.cx.clone();
        self.cx
            .foreground_executor()
            .spawn(async move { cx.update(|cx| Self::clear(&workspace, cx)) })
            .detach();
    }
}

/// Notes in `reopening` the project whose server is gone that it opens anew,
/// see [`is_being_reopened`].
async fn open_remote_project_noting_reopen(
    connection_options: RemoteConnectionOptions,
    paths: Vec<PathBuf>,
    app_state: Arc<AppState>,
    mut open_options: workspace::OpenOptions,
    reopening: &mut Option<WeakEntity<Workspace>>,
    cx: &mut AsyncApp,
) -> Result<WindowHandle<MultiWorkspace>> {
    let created_new_window = open_options.requesting_window.is_none();

    let (existing, open_visible) = find_existing_workspace(
        &paths,
        &open_options,
        &SerializedWorkspaceLocation::Remote(connection_options.clone()),
        cx,
    )
    .await;
    let mut stale_workspace = None;

    if let Some((existing_window, existing_workspace)) = existing {
        let remote_connection = cx.update(|cx| {
            existing_workspace
                .read(cx)
                .project()
                .read(cx)
                .remote_client()
                .and_then(|client| client.read(cx).remote_connection())
        });

        if let Some(remote_connection) = remote_connection {
            let (resolved_paths, paths_with_positions) =
                determine_paths_with_positions(&remote_connection, paths).await;

            let open_results = existing_window
                .update(cx, |multi_workspace, window, cx| {
                    window.activate_window();
                    multi_workspace.activate(existing_workspace.clone(), None, window, cx);
                    existing_workspace.update(cx, |workspace, cx| {
                        workspace.open_paths(
                            resolved_paths,
                            OpenOptions {
                                visible: Some(open_visible),
                                ..Default::default()
                            },
                            None,
                            window,
                            cx,
                        )
                    })
                })?
                .await;

            _ = existing_window.update(cx, |multi_workspace, _, cx| {
                let workspace = multi_workspace.workspace().clone();
                workspace.update(cx, |workspace, cx| {
                    for item in open_results.iter().flatten() {
                        if let Err(e) = item {
                            workspace.show_error(format!("{e}"), cx);
                        }
                    }
                });
            });

            let items = open_results
                .into_iter()
                .map(|r| r.and_then(|r| r.ok()))
                .collect::<Vec<_>>();
            navigate_to_positions(&existing_window, items, &paths_with_positions, cx);

            return Ok(existing_window);
        }
        // If the remote connection is dead (e.g. server not running after failed reconnect),
        // fall through to establish a fresh connection instead of showing an error.
        log::info!(
            "existing remote workspace found but connection is dead, starting fresh connection"
        );
        // In the window that asks, the new project takes the dead one's place
        // and its saved workspace, as with the Reconnect button; the dead one
        // would stay next to it, with its terminals.
        if open_options.requesting_window == Some(existing_window) {
            // Another open of it, Zed's Reconnect or the Claude sidebar's,
            // is opening it anew already, and a second one would open the
            // folder twice, with a server of its own.
            let id = existing_workspace.entity_id();
            let already =
                cx.update(|cx| !cx.default_global::<ReopeningWorkspaces>().0.insert(id));
            if already {
                return Ok(existing_window);
            }
            *reopening = Some(existing_workspace.downgrade());
            // Its saved workspace goes to the new project, also when its
            // connection comes back while the new one connects.
            existing_workspace.update(cx, |workspace, _| workspace.hand_over_saved_workspace(true));
            open_options.workspace_id = open_options
                .workspace_id
                .or_else(|| existing_workspace.read_with(cx, |workspace, _| workspace.database_id()));
            stale_workspace = Some(existing_workspace.downgrade());
        }
    }

    // The project taking the dead one's place shows its connection prompt
    // there, in place of its Disconnected overlay, which would refuse the
    // prompt: the Claude sidebar opens it anew without that overlay's
    // Reconnect. The overlay comes back if no project opens.
    // The project in front before goes back in front when nothing opens.
    let mut dismissed_overlay = None;
    let mut in_front_before = None;
    let mut keys_before = None;
    if let Some(stale) = stale_workspace.as_ref().and_then(|stale| stale.upgrade())
        && let Some(window) = open_options.requesting_window
    {
        dismissed_overlay = window
            .update(cx, |multi_workspace, window, cx| {
                in_front_before = Some(multi_workspace.workspace().downgrade());
                keys_before = window.focused(cx);
                multi_workspace.activate(stale.clone(), None, window, cx);
                DisconnectedOverlay::dismiss_for_reopen(&stale, cx)
            })
            .ok()
            .flatten();
    }
    let mut opened_project = false;
    let mut place_taken = None;

    let (window, initial_workspace) = if let Some(window) = open_options.requesting_window {
        let workspace = window.update(cx, |multi_workspace, _, _| {
            multi_workspace.workspace().clone()
        })?;
        (window, workspace)
    } else {
        let (workspace_position, place) = workspace::claim_remote_workspace_place(
            connection_options.clone(),
            &paths,
            open_options.workspace_id,
            cx,
        )
        .await
        .context("fetching remote workspace position from db")?;
        // The new window opens with the saved workspace whose place it takes.
        if place.is_held() {
            open_options.workspace_id = open_options
                .workspace_id
                .or(workspace_position.workspace_id);
        }
        place_taken = Some(place);

        let mut options =
            cx.update(|cx| (app_state.build_window_options)(workspace_position.display, cx));
        options.window_bounds = workspace_position.window_bounds;

        let window = cx.open_window(options, |window, cx| {
            let project = project::Project::local(
                app_state.client.clone(),
                app_state.node_runtime.clone(),
                app_state.user_store.clone(),
                app_state.languages.clone(),
                app_state.fs.clone(),
                None,
                project::LocalProjectFlags {
                    init_worktree_trust: false,
                    ..Default::default()
                },
                cx,
            );
            let workspace = cx.new(|cx| {
                let mut workspace = Workspace::new(None, project, app_state.clone(), window, cx);
                workspace.centered_layout = workspace_position.centered_layout;
                workspace
            });
            // Noted before the window's first effects run, as its terminal
            // panel asks for a shell in them.
            cx.default_global::<ConnectingStandIns>()
                .0
                .insert(workspace.entity_id());
            cx.new(|cx| MultiWorkspace::new(workspace, window, cx))
        })?;
        let workspace = window.update(cx, |multi_workspace, _, _cx| {
            multi_workspace.workspace().clone()
        })?;
        (window, workspace)
    };

    let mut busy = None;
    loop {
        let (cancel_tx, mut cancel_rx) = oneshot::channel();
        let delegate = window.update(cx, {
            let paths = paths.clone();
            let connection_options = connection_options.clone();
            let initial_workspace = initial_workspace.clone();
            move |_multi_workspace: &mut MultiWorkspace, window, cx| {
                window.activate_window();
                initial_workspace.update(cx, |workspace, cx| {
                    workspace.hide_modal(window, cx);
                    workspace.toggle_modal(window, cx, |window, cx| {
                        RemoteConnectionModal::new(&connection_options, paths, window, cx)
                    });

                    let Some(modal) = workspace.active_modal::<RemoteConnectionModal>(cx) else {
                        return Ok(None);
                    };
                    let ui = modal.read(cx).prompt.clone();

                    // Another connection's dialog that still runs stays: this
                    // open fails rather than cancel that one.
                    ui.update(cx, |ui, _cx| ui.set_cancellation_tx(cancel_tx))?;
                    // It holds the keys on this project while the host asks.
                    let shows_on = cx.weak_entity();
                    ui.update(cx, |ui, _| ui.show_on(shows_on));

                    anyhow::Ok(Some(Arc::new(RemoteClientDelegate::new(
                        window.window_handle(),
                        ui.downgrade(),
                        if let RemoteConnectionOptions::Ssh(options) = &connection_options {
                            options
                                .password
                                .as_deref()
                                .and_then(|pw| EncryptedPassword::try_from(pw).ok())
                        } else {
                            None
                        },
                    ))))
                })
            }
        })?;
        // Another connection's dialog that still runs: the open fails after
        // putting back what it moved, as for a failed connection.
        let delegate = match delegate {
            Ok(delegate) => delegate,
            Err(error) => {
                busy = Some(error);
                None
            }
        };

        let Some(delegate) = delegate else { break };

        let connection = remote::connect(connection_options.clone(), delegate.clone(), cx);
        let connection = select! {
            _ = cancel_rx => {
                initial_workspace.update(cx, |workspace, cx| {
                    if let Some(ui) = workspace.active_modal::<RemoteConnectionModal>(cx) {
                        ui.update(cx, |modal, cx| modal.finished(cx))
                    }
                });

                break;
            },
            result = connection.fuse() => result,
        };
        let remote_connection = match connection {
            Ok(connection) => connection,
            Err(e) => {
                initial_workspace.update(cx, |workspace, cx| {
                    if let Some(ui) = workspace.active_modal::<RemoteConnectionModal>(cx) {
                        ui.update(cx, |modal, cx| modal.finished(cx))
                    }
                });
                log::error!("Failed to open project: {e:#}");
                let response = window
                    .update(cx, |_, window, cx| {
                        window.prompt(
                            PromptLevel::Critical,
                            match connection_options {
                                RemoteConnectionOptions::Ssh(_) => "Failed to connect over SSH",
                                RemoteConnectionOptions::Wsl(_) => "Failed to connect to WSL",
                                RemoteConnectionOptions::Docker(_) => {
                                    "Failed to connect to Dev Container"
                                }
                                #[cfg(any(test, feature = "test-support"))]
                                RemoteConnectionOptions::Mock(_) => {
                                    "Failed to connect to mock server"
                                }
                            },
                            Some(&format!("{e:#}")),
                            &["Retry", "Cancel"],
                            cx,
                        )
                    })?
                    .await;

                if response == Ok(0) {
                    continue;
                }

                if created_new_window {
                    window
                        .update(cx, |_, window, _| window.remove_window())
                        .ok();
                }
                break;
            }
        };

        let (paths, paths_with_positions) =
            determine_paths_with_positions(&remote_connection, paths.clone()).await;

        // The project opens with the saved workspace the window keeps, also
        // when it tries again.
        if let Some(place) = place_taken.as_mut() {
            place.lend_to(window);
        }
        let opened = cx
            .update(|cx| {
                workspace::open_remote_project_with_new_connection(
                    window,
                    remote_connection,
                    cancel_rx,
                    delegate.clone(),
                    app_state.clone(),
                    paths.clone(),
                    open_options.workspace_id,
                    cx,
                )
            })
            .await;

        initial_workspace.update(cx, |workspace, cx| {
            if let Some(ui) = workspace.active_modal::<RemoteConnectionModal>(cx) {
                ui.update(cx, |modal, cx| modal.finished(cx))
            }
        });

        match opened {
            Err(e) => {
                log::error!("Failed to open project: {e:#}");
                let response = window
                    .update(cx, |_, window, cx| {
                        window.prompt(
                            PromptLevel::Critical,
                            match connection_options {
                                RemoteConnectionOptions::Ssh(_) => "Failed to connect over SSH",
                                RemoteConnectionOptions::Wsl(_) => "Failed to connect to WSL",
                                RemoteConnectionOptions::Docker(_) => {
                                    "Failed to connect to Dev Container"
                                }
                                #[cfg(any(test, feature = "test-support"))]
                                RemoteConnectionOptions::Mock(_) => {
                                    "Failed to connect to mock server"
                                }
                            },
                            Some(&format!("{e:#}")),
                            &["Retry", "Cancel"],
                            cx,
                        )
                    })?
                    .await;
                if response == Ok(0) {
                    continue;
                }

                if created_new_window {
                    window
                        .update(cx, |_, window, _| window.remove_window())
                        .ok();
                }
                initial_workspace.update(cx, |workspace, cx| {
                    trusted_worktrees::track_worktree_trust(
                        workspace.project().read(cx).worktree_store(),
                        None,
                        None,
                        None,
                        cx,
                    );
                });
            }

            Ok((opened, items)) => {
                navigate_to_positions(&window, items, &paths_with_positions, cx);
                // A Cancel while the server starts opens no project, and the
                // dead one stays, also next to an older one of the folder.
                if let Some(opened) = opened {
                    opened_project = true;
                    if let Some(stale_workspace) =
                        stale_workspace.as_ref().and_then(|stale| stale.upgrade())
                    {
                        remove_replaced_workspace(window, stale_workspace, &opened, cx).await?;
                    }
                }
            }
        }

        break;
    }

    if !opened_project && let Some(stale) = stale_workspace.and_then(|stale| stale.upgrade()) {
        window
            .update(cx, |multi_workspace, window, cx| {
                // Only while the window still shows the project this open
                // brought forward: you may have gone to another one since.
                let restored = if let Some(before) =
                    in_front_before.and_then(|before| before.upgrade())
                    && before != stale
                    && *multi_workspace.workspace() == stale
                    && multi_workspace.workspaces().any(|workspace| *workspace == before)
                {
                    multi_workspace.activate(before, None, window, cx);
                    true
                } else {
                    false
                };
                if let Some(server_not_running) = dismissed_overlay {
                    let in_front = multi_workspace.workspace().clone();
                    // What had the keys, as the Claude box you typed in, not
                    // the project's center pane.
                    let keys_to = (in_front != stale).then(|| {
                        let had_them = if restored {
                            keys_before.clone()
                        } else {
                            window.focused(cx)
                        };
                        had_them.unwrap_or_else(|| in_front.read(cx).focus_handle(cx))
                    });
                    DisconnectedOverlay::show_again(
                        &stale,
                        server_not_running,
                        keys_to,
                        window,
                        cx,
                    );
                }
            })
            .log_err();
    }

    if let Some(error) = busy {
        return Err(error);
    }
    Ok(window)
}

/// Opens anew `stale`, a project of `window` whose server is gone, behind
/// the project in front, for the Claude sidebar: over the connection to its
/// host that runs, which asks nothing, so no dialog shows, nothing comes
/// forward and the keys stay where they are. As with [`open_remote_project`],
/// the new project gets the stale one's saved workspace and takes its place,
/// and another open of the project meanwhile returns at once
/// ([`is_being_reopened`]). When it fails, as without a connection to the
/// host that runs, the stale project stays as it is. An open that takes
/// longer than `time_limit` is given up while the new project isn't in the
/// window, which leaves nothing behind; once it is, the open goes on to its
/// end, as it would leave the project restored halfway. Until 2026-11-19
/// only the project in front opened anew by itself after its host's daily
/// reboot, and each other project of the window at the first click on one
/// of its sessions, which waited for it.
pub async fn reopen_remote_project_behind(
    stale: Entity<Workspace>,
    window: WindowHandle<MultiWorkspace>,
    time_limit: Duration,
    cx: &mut AsyncApp,
) -> Result<Entity<Workspace>> {
    let (connection_options, paths, app_state, saved_workspace) = cx.update(|cx| {
        let workspace = stale.read(cx);
        let paths: Vec<PathBuf> = workspace
            .root_paths(cx)
            .iter()
            .map(|path| path.to_path_buf())
            .collect();
        (
            workspace.project().read(cx).remote_connection_options(cx),
            paths,
            workspace.app_state().clone(),
            workspace.database_id(),
        )
    });
    let connection_options = connection_options.context("the project isn't on a host")?;
    anyhow::ensure!(
        cx.update(|cx| remote::has_active_connection(&connection_options, cx)),
        "no connection to the host runs"
    );
    let id = stale.entity_id();
    let already = cx.update(|cx| !cx.default_global::<ReopeningWorkspaces>().0.insert(id));
    anyhow::ensure!(!already, "the project is being opened anew already");
    let mut reopening = ReopenMark {
        workspace: Some(stale.downgrade()),
        cx: cx.clone(),
    };
    stale.update(cx, |workspace, _| workspace.hand_over_saved_workspace(true));
    let open = cx.spawn({
        let connection_options = connection_options.clone();
        let paths = paths.clone();
        async move |cx| {
            if let Some(saved_workspace) = saved_workspace {
                window.update(cx, |multi_workspace, _, _| {
                    multi_workspace.reopen_with_saved_workspace(paths.clone(), saved_workspace)
                })?;
            }
            let session = cx
                .update(|cx| {
                    remote_connection::connect_reusing_pool(connection_options.clone(), cx)
                })
                .await?
                .context("the connection was cancelled")?;
            let project = cx.update(|cx| {
                project::Project::remote(
                    session,
                    app_state.client.clone(),
                    app_state.node_runtime.clone(),
                    app_state.user_store.clone(),
                    app_state.languages.clone(),
                    app_state.fs.clone(),
                    true,
                    cx,
                )
            });
            let (opened, _) = workspace::open_remote_project_with_existing_connection_in(
                connection_options,
                project,
                paths,
                app_state,
                window,
                None,
                None,
                workspace::OpenMode::Add,
                cx,
            )
            .await?;
            anyhow::Ok(opened)
        }
    });
    let timeout = cx.background_executor().timer(time_limit);
    let opened = match futures::future::select(open, timeout).await {
        futures::future::Either::Left((opened, _)) => opened,
        futures::future::Either::Right((_, open)) => {
            let joined = window
                .update(cx, |multi_workspace, _, cx| {
                    let paths = util::path_list::PathList::new(&paths);
                    multi_workspace
                        .workspace_for_paths(&paths, Some(&connection_options), cx)
                        .is_some_and(|newest| newest != stale)
                })
                .unwrap_or(false);
            if joined {
                open.await
            } else {
                Err(anyhow::anyhow!("it took too long"))
            }
        }
    };
    let opened = match opened {
        Ok(opened) => remove_replaced_workspace(window, stale.clone(), &opened, cx)
            .await
            .map(|()| opened),
        Err(error) => Err(error),
    };
    // Cleared before this returns, as the sidebar then asks whether another
    // open still opens the project.
    if let Some(workspace) = reopening.workspace.take() {
        cx.update(|cx| ReopenMark::clear(&workspace, cx));
    }
    if opened.is_err() {
        window
            .update(cx, |multi_workspace, _, _| multi_workspace.forget_reopen_with())
            .log_err();
    }
    opened
}

/// Removes a project whose connection is gone once `replacement`, the one
/// opened for it, took its place in the window, unless unsaved changes of it
/// wouldn't come back.
pub(crate) async fn remove_replaced_workspace(
    window: WindowHandle<MultiWorkspace>,
    stale_workspace: Entity<Workspace>,
    replacement: &Entity<Workspace>,
    cx: &mut AsyncApp,
) -> Result<()> {
    let removed = window.update(cx, |multi_workspace, window, cx| {
        let stale = stale_workspace.read(cx);
        let keeps_unsaved_changes = ProjectSettings::get_global(cx)
            .session
            .restore_unsaved_buffers
            || !stale.items(cx).any(|item| item.is_dirty(cx));
        let stale_paths = stale.root_paths(cx);
        let replaced = replacement != &stale_workspace
            && replacement.read(cx).root_paths(cx) == stale_paths
            && multi_workspace
                .workspaces()
                .any(|workspace| workspace == replacement);
        let shown = multi_workspace
            .workspaces()
            .any(|workspace| *workspace == stale_workspace);
        if shown && replaced && !keeps_unsaved_changes {
            let saved_workspace = stale_workspace.read(cx).database_id();
            if saved_workspace.is_some() && saved_workspace == replacement.read(cx).database_id() {
                stale_workspace.update(cx, |stale, _| stale.forget_database_id());
            }
        }
        (shown && replaced && keeps_unsaved_changes).then(|| {
            multi_workspace.remove(
                [stale_workspace.clone()],
                workspace::RemovalIntent::KeepProject,
                window,
                cx,
            )
        })
    })?;
    if let Some(removed) = removed {
        removed.await?;
    }
    Ok(())
}

pub fn navigate_to_positions(
    window: &WindowHandle<MultiWorkspace>,
    items: impl IntoIterator<Item = Option<Box<dyn workspace::item::ItemHandle>>>,
    positions: &[PathWithPosition],
    cx: &mut AsyncApp,
) {
    for (item, path) in items.into_iter().zip(positions) {
        let Some(item) = item else {
            continue;
        };
        let Some(row) = path.row else {
            continue;
        };
        if let Some(active_editor) = item.downcast::<Editor>() {
            window
                .update(cx, |_, window, cx| {
                    active_editor.update(cx, |editor, cx| {
                        let row = row.saturating_sub(1);
                        let col = path.column.unwrap_or(0).saturating_sub(1);
                        let Some(buffer) = editor.buffer().read(cx).as_singleton() else {
                            return;
                        };
                        let buffer_snapshot = buffer.read(cx).snapshot();
                        let point = buffer_snapshot.point_from_external_input(row, col);
                        editor.go_to_singleton_buffer_point(point, window, cx);
                    });
                })
                .ok();
        }
    }
}

pub(crate) async fn determine_paths_with_positions(
    remote_connection: &Arc<dyn RemoteConnection>,
    mut paths: Vec<PathBuf>,
) -> (Vec<PathBuf>, Vec<PathWithPosition>) {
    let mut paths_with_positions = Vec::<PathWithPosition>::new();
    for path in &mut paths {
        if let Some(path_str) = path.to_str() {
            let path_with_position = PathWithPosition::parse_str(&path_str);
            if path_with_position.row.is_some() {
                if !path_exists(&remote_connection, &path).await {
                    *path = path_with_position.path.clone();
                    paths_with_positions.push(path_with_position);
                    continue;
                }
            }
        }
        paths_with_positions.push(PathWithPosition::from_path(path.clone()))
    }
    (paths, paths_with_positions)
}

async fn path_exists(connection: &Arc<dyn RemoteConnection>, path: &Path) -> bool {
    let Ok(command) = connection.build_command(
        Some("test".to_string()),
        &["-e".to_owned(), path.to_string_lossy().to_string()],
        &Default::default(),
        None,
        None,
        Interactive::No,
    ) else {
        return false;
    };
    let Ok(mut child) = util::command::new_command(command.program)
        .args(command.args)
        .envs(command.env)
        .spawn()
    else {
        return false;
    };
    child.status().await.is_ok_and(|status| status.success())
}

#[cfg(test)]
mod tests {
    use super::*;
    use extension::ExtensionHostProxy;
    use fs::FakeFs;
    use gpui::VisualTestContext;
    use gpui::{AppContext, TestAppContext};
    use http_client::BlockedHttpClient;
    use node_runtime::NodeRuntime;
    use remote::RemoteClient;
    use remote_server::{HeadlessAppState, HeadlessProject};
    use serde_json::json;
    use std::time::Duration;
    use util::path;
    use workspace::find_existing_workspace;

    #[gpui::test]
    async fn test_open_remote_project_with_mock_connection(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        let app_state = init_test(cx);
        let executor = cx.executor();

        cx.update(|cx| {
            release_channel::init(semver::Version::new(0, 0, 0), cx);
        });
        server_cx.update(|cx| {
            release_channel::init(semver::Version::new(0, 0, 0), cx);
        });

        let (opts, server_session, connect_guard) = RemoteClient::fake_server(cx, server_cx);

        let remote_fs = FakeFs::new(server_cx.executor());
        remote_fs
            .insert_tree(
                path!("/project"),
                json!({
                    "src": {
                        "main.rs": "fn main() {}",
                    },
                    "README.md": "# Test Project",
                }),
            )
            .await;

        server_cx.update(HeadlessProject::init);
        let http_client = Arc::new(BlockedHttpClient);
        let node_runtime = NodeRuntime::unavailable();
        let languages = Arc::new(language::LanguageRegistry::new(server_cx.executor()));
        let proxy = Arc::new(ExtensionHostProxy::new());

        let _headless = server_cx.new(|cx| {
            HeadlessProject::new(
                HeadlessAppState {
                    session: server_session,
                    fs: remote_fs.clone(),
                    http_client,
                    node_runtime,
                    languages,
                    extension_host_proxy: proxy,
                    startup_time: std::time::Instant::now(),
                },
                false,
                cx,
            )
        });

        drop(connect_guard);

        let paths = vec![PathBuf::from(path!("/project"))];
        let open_options = workspace::OpenOptions::default();

        let mut async_cx = cx.to_async();
        let result = open_remote_project(opts, paths, app_state, open_options, &mut async_cx).await;

        executor.run_until_parked();

        assert!(result.is_ok(), "open_remote_project should succeed");

        let windows = cx.update(|cx| cx.windows().len());
        assert_eq!(windows, 1, "Should have opened a window");

        let multi_workspace_handle =
            cx.update(|cx| cx.windows()[0].downcast::<MultiWorkspace>().unwrap());

        multi_workspace_handle
            .update(cx, |multi_workspace, _, cx| {
                let workspace = multi_workspace.workspace().clone();
                workspace.update(cx, |workspace, cx| {
                    let project = workspace.project().read(cx);
                    assert!(project.is_remote(), "Project should be a remote project");
                });
            })
            .unwrap();
    }

    #[gpui::test]
    async fn test_reuse_existing_remote_workspace_window(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        let app_state = init_test(cx);
        let executor = cx.executor();

        cx.update(|cx| {
            release_channel::init(semver::Version::new(0, 0, 0), cx);
        });
        server_cx.update(|cx| {
            release_channel::init(semver::Version::new(0, 0, 0), cx);
        });

        let (opts, server_session, connect_guard) = RemoteClient::fake_server(cx, server_cx);

        let remote_fs = FakeFs::new(server_cx.executor());
        remote_fs
            .insert_tree(
                path!("/project"),
                json!({
                    "src": {
                        "main.rs": "fn main() {}",
                        "lib.rs": "pub fn hello() {}",
                    },
                    "README.md": "# Test Project",
                }),
            )
            .await;

        server_cx.update(HeadlessProject::init);
        let http_client = Arc::new(BlockedHttpClient);
        let node_runtime = NodeRuntime::unavailable();
        let languages = Arc::new(language::LanguageRegistry::new(server_cx.executor()));
        let proxy = Arc::new(ExtensionHostProxy::new());

        let _headless = server_cx.new(|cx| {
            HeadlessProject::new(
                HeadlessAppState {
                    session: server_session,
                    fs: remote_fs.clone(),
                    http_client,
                    node_runtime,
                    languages,
                    extension_host_proxy: proxy,
                    startup_time: std::time::Instant::now(),
                },
                false,
                cx,
            )
        });

        drop(connect_guard);

        // First open: create a new window for the remote project.
        let paths = vec![PathBuf::from(path!("/project"))];
        let mut async_cx = cx.to_async();
        open_remote_project(
            opts.clone(),
            paths,
            app_state.clone(),
            workspace::OpenOptions::default(),
            &mut async_cx,
        )
        .await
        .expect("first open_remote_project should succeed");

        executor.run_until_parked();

        assert_eq!(
            cx.update(|cx| cx.windows().len()),
            1,
            "First open should create exactly one window"
        );

        let first_window = cx.update(|cx| cx.windows()[0].downcast::<MultiWorkspace>().unwrap());

        // Verify find_existing_workspace discovers the remote workspace.
        let search_paths = vec![PathBuf::from(path!("/project/src/lib.rs"))];
        let (found, _open_visible) = find_existing_workspace(
            &search_paths,
            &workspace::OpenOptions::default(),
            &SerializedWorkspaceLocation::Remote(opts.clone()),
            &mut async_cx,
        )
        .await;

        assert!(
            found.is_some(),
            "find_existing_workspace should locate the existing remote workspace"
        );
        let (found_window, _found_workspace) = found.unwrap();
        assert_eq!(
            found_window, first_window,
            "find_existing_workspace should return the same window"
        );

        // Second open with the same connection options should reuse the window.
        let second_paths = vec![PathBuf::from(path!("/project/src/lib.rs"))];
        open_remote_project(
            opts.clone(),
            second_paths,
            app_state.clone(),
            workspace::OpenOptions::default(),
            &mut async_cx,
        )
        .await
        .expect("second open_remote_project should succeed via reuse");

        executor.run_until_parked();

        assert_eq!(
            cx.update(|cx| cx.windows().len()),
            1,
            "Second open should reuse the existing window, not create a new one"
        );

        let still_first_window =
            cx.update(|cx| cx.windows()[0].downcast::<MultiWorkspace>().unwrap());
        assert_eq!(
            still_first_window, first_window,
            "The window handle should be the same after reuse"
        );
    }

    #[gpui::test]
    async fn test_reopen_existing_remote_root_treats_root_as_directory(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        let app_state = init_test(cx);
        let executor = cx.executor();

        cx.update(|cx| {
            release_channel::init(semver::Version::new(0, 0, 0), cx);
        });
        server_cx.update(|cx| {
            release_channel::init(semver::Version::new(0, 0, 0), cx);
        });

        let (opts, server_session, connect_guard) = RemoteClient::fake_server(cx, server_cx);

        let remote_fs = FakeFs::new(server_cx.executor());
        let remote_home = paths::home_dir();
        let canonical_project_path = remote_home.join("remote-reopen-root-project");
        remote_fs
            .insert_tree(
                &canonical_project_path,
                json!({
                    "src": {
                        "main.rs": "fn main() {}",
                    },
                    "README.md": "# Test Project",
                }),
            )
            .await;

        server_cx.update(HeadlessProject::init);
        let http_client = Arc::new(BlockedHttpClient);
        let node_runtime = NodeRuntime::unavailable();
        let languages = Arc::new(language::LanguageRegistry::new(server_cx.executor()));
        let proxy = Arc::new(ExtensionHostProxy::new());

        let _headless = server_cx.new(|cx| {
            HeadlessProject::new(
                HeadlessAppState {
                    session: server_session,
                    fs: remote_fs.clone(),
                    http_client,
                    node_runtime,
                    languages,
                    extension_host_proxy: proxy,
                    startup_time: std::time::Instant::now(),
                },
                false,
                cx,
            )
        });

        drop(connect_guard);

        let mut async_cx = cx.to_async();
        let window = open_remote_project(
            opts,
            vec![canonical_project_path.clone()],
            app_state,
            workspace::OpenOptions::default(),
            &mut async_cx,
        )
        .await
        .expect("initial open_remote_project should succeed");

        executor.run_until_parked();

        let open_results = window
            .update(cx, |multi_workspace, window, cx| {
                let workspace = multi_workspace.workspace().clone();
                workspace.update(cx, |workspace, cx| {
                    workspace.open_paths(
                        vec![canonical_project_path.clone()],
                        workspace::OpenOptions {
                            visible: Some(workspace::OpenVisible::All),
                            ..Default::default()
                        },
                        None,
                        window,
                        cx,
                    )
                })
            })
            .unwrap()
            .await;

        assert_eq!(open_results.len(), 1, "should return one open result");
        assert!(
            open_results[0].is_none(),
            "reopening a remote root directory should not try to open it as a file"
        );
    }

    #[gpui::test]
    async fn test_reconnect_when_server_not_running(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        let app_state = init_test(cx);
        let executor = cx.executor();

        cx.update(|cx| {
            release_channel::init(semver::Version::new(0, 0, 0), cx);
        });
        server_cx.update(|cx| {
            release_channel::init(semver::Version::new(0, 0, 0), cx);
        });

        let (opts, server_session, connect_guard) = RemoteClient::fake_server(cx, server_cx);

        let remote_fs = FakeFs::new(server_cx.executor());
        remote_fs
            .insert_tree(
                path!("/project"),
                json!({
                    "src": {
                        "main.rs": "fn main() {}",
                    },
                }),
            )
            .await;

        server_cx.update(HeadlessProject::init);
        let http_client = Arc::new(BlockedHttpClient);
        let node_runtime = NodeRuntime::unavailable();
        let languages = Arc::new(language::LanguageRegistry::new(server_cx.executor()));
        let proxy = Arc::new(ExtensionHostProxy::new());

        let _headless = server_cx.new(|cx| {
            HeadlessProject::new(
                HeadlessAppState {
                    session: server_session,
                    fs: remote_fs.clone(),
                    http_client: http_client.clone(),
                    node_runtime: node_runtime.clone(),
                    languages: languages.clone(),
                    extension_host_proxy: proxy.clone(),
                    startup_time: std::time::Instant::now(),
                },
                false,
                cx,
            )
        });

        drop(connect_guard);

        // Open the remote project normally.
        let paths = vec![PathBuf::from(path!("/project"))];
        let mut async_cx = cx.to_async();
        open_remote_project(
            opts.clone(),
            paths.clone(),
            app_state.clone(),
            workspace::OpenOptions::default(),
            &mut async_cx,
        )
        .await
        .expect("initial open should succeed");

        executor.run_until_parked();

        assert_eq!(cx.update(|cx| cx.windows().len()), 1);
        let window = cx.update(|cx| cx.windows()[0].downcast::<MultiWorkspace>().unwrap());

        // Force the remote client into ServerNotRunning state (simulates the
        // scenario where the remote server died and reconnection failed).
        window
            .update(cx, |multi_workspace, _, cx| {
                let workspace = multi_workspace.workspace().clone();
                workspace.update(cx, |workspace, cx| {
                    let client = workspace
                        .project()
                        .read(cx)
                        .remote_client()
                        .expect("should have remote client");
                    client.update(cx, |client, cx| {
                        client.force_server_not_running(cx);
                    });
                });
            })
            .unwrap();

        executor.run_until_parked();

        // Register a new mock server under the same options so the reconnect
        // path can establish a fresh connection.
        let (server_session_2, connect_guard_2) =
            RemoteClient::fake_server_with_opts(&opts, cx, server_cx);

        let _headless_2 = server_cx.new(|cx| {
            HeadlessProject::new(
                HeadlessAppState {
                    session: server_session_2,
                    fs: remote_fs.clone(),
                    http_client,
                    node_runtime,
                    languages,
                    extension_host_proxy: proxy,
                    startup_time: std::time::Instant::now(),
                },
                false,
                cx,
            )
        });

        drop(connect_guard_2);

        // Simulate clicking "Reconnect": calls open_remote_project with
        // replace_window pointing to the existing window.
        let result = open_remote_project(
            opts,
            paths,
            app_state,
            workspace::OpenOptions {
                requesting_window: Some(window),
                ..Default::default()
            },
            &mut async_cx,
        )
        .await;

        executor.run_until_parked();

        assert!(
            result.is_ok(),
            "reconnect should succeed but got: {:?}",
            result.err()
        );

        // Should still be a single window with a working remote project.
        assert_eq!(cx.update(|cx| cx.windows().len()), 1);

        window
            .update(cx, |multi_workspace, _, cx| {
                let workspace = multi_workspace.workspace().clone();
                workspace.update(cx, |workspace, cx| {
                    assert!(
                        workspace.project().read(cx).is_remote(),
                        "project should be remote after reconnect"
                    );
                });
            })
            .unwrap();
    }

    /// A new window of a folder opens with the saved workspace whose place it
    /// took, which a second new window of the folder doesn't take while the
    /// first one connects.
    #[gpui::test]
    async fn test_a_new_window_keeps_the_place_it_took_while_it_connects(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        let app_state = init_test(cx);
        let executor = cx.executor();
        cx.update(|cx| release_channel::init(semver::Version::new(0, 0, 0), cx));
        server_cx.update(|cx| release_channel::init(semver::Version::new(0, 0, 0), cx));

        let remote_fs = FakeFs::new(server_cx.executor());
        remote_fs
            .insert_tree(path!("/project"), json!({ "main.rs": "fn main() {}" }))
            .await;
        server_cx.update(HeadlessProject::init);
        let start_server = |session, server_cx: &mut TestAppContext| {
            server_cx.new(|cx| {
                HeadlessProject::new(
                    HeadlessAppState {
                        session,
                        fs: remote_fs.clone(),
                        http_client: Arc::new(BlockedHttpClient),
                        node_runtime: NodeRuntime::unavailable(),
                        languages: Arc::new(language::LanguageRegistry::new(
                            cx.background_executor().clone(),
                        )),
                        extension_host_proxy: Arc::new(ExtensionHostProxy::new()),
                        startup_time: std::time::Instant::now(),
                    },
                    false,
                    cx,
                )
            })
        };

        // A window of the folder that closed left its saved workspace.
        let (opts, server_session, connect_guard) = RemoteClient::fake_server(cx, server_cx);
        let _server = start_server(server_session, server_cx);
        drop(connect_guard);
        let paths = vec![PathBuf::from(path!("/project"))];
        let mut async_cx = cx.to_async();
        let window = open_remote_project(
            opts.clone(),
            paths.clone(),
            app_state.clone(),
            workspace::OpenOptions::default(),
            &mut async_cx,
        )
        .await
        .expect("first open should succeed");
        executor.run_until_parked();
        let saved_workspace = window
            .read_with(cx, |multi_workspace, cx| {
                multi_workspace.workspace().read(cx).database_id()
            })
            .unwrap();
        assert!(saved_workspace.is_some());
        // Its connection ends with it, so the next window connects anew.
        window
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace
                    .workspace()
                    .read(cx)
                    .project()
                    .read(cx)
                    .remote_client()
                    .expect("should have remote client")
                    .update(cx, |client, cx| client.force_server_not_running(cx));
                window.remove_window();
            })
            .unwrap();
        executor.run_until_parked();

        // A new window of the folder, whose connection takes a while.
        let (server_session_2, connect_guard_2) =
            RemoteClient::fake_server_with_opts(&opts, cx, server_cx);
        let _server_2 = start_server(server_session_2, server_cx);
        let opening = cx.spawn({
            let opts = opts.clone();
            let paths = paths.clone();
            async move |mut cx| {
                open_remote_project(
                    opts,
                    paths,
                    app_state,
                    workspace::OpenOptions::default(),
                    &mut cx,
                )
                .await
            }
        });
        executor.run_until_parked();
        let second_window = cx
            .update(|cx| workspace::remote_workspace_position_from_db(opts.clone(), &paths, None, cx))
            .await
            .unwrap();
        assert_ne!(second_window.workspace_id, saved_workspace);

        drop(connect_guard_2);
        let window = opening.await.expect("second open should succeed");
        executor.run_until_parked();
        let opened_with = window
            .read_with(cx, |multi_workspace, cx| {
                multi_workspace.workspace().read(cx).database_id()
            })
            .unwrap();
        assert_eq!(opened_with, saved_workspace);
    }

    /// With unsaved changes that wouldn't come back, Reconnect keeps the dead
    /// project next to the new one, which takes its saved workspace; the dead
    /// one saves no more, as the two would write over each other's.
    #[gpui::test]
    async fn test_a_dead_project_kept_for_unsaved_changes_leaves_its_saved_workspace(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        let app_state = init_test(cx);
        let executor = cx.executor();
        cx.update(|cx| {
            release_channel::init(semver::Version::new(0, 0, 0), cx);
            <settings::SettingsStore as gpui::UpdateGlobal>::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings
                        .session
                        .get_or_insert_default()
                        .restore_unsaved_buffers = Some(false);
                });
            });
        });
        server_cx.update(|cx| release_channel::init(semver::Version::new(0, 0, 0), cx));

        let remote_fs = FakeFs::new(server_cx.executor());
        remote_fs
            .insert_tree(path!("/project"), json!({ "main.rs": "fn main() {}" }))
            .await;
        server_cx.update(HeadlessProject::init);
        let start_server = |session, server_cx: &mut TestAppContext| {
            server_cx.new(|cx| {
                HeadlessProject::new(
                    HeadlessAppState {
                        session,
                        fs: remote_fs.clone(),
                        http_client: Arc::new(BlockedHttpClient),
                        node_runtime: NodeRuntime::unavailable(),
                        languages: Arc::new(language::LanguageRegistry::new(
                            cx.background_executor().clone(),
                        )),
                        extension_host_proxy: Arc::new(ExtensionHostProxy::new()),
                        startup_time: std::time::Instant::now(),
                    },
                    false,
                    cx,
                )
            })
        };

        let (opts, server_session, connect_guard) = RemoteClient::fake_server(cx, server_cx);
        let _server = start_server(server_session, server_cx);
        drop(connect_guard);
        let paths = vec![PathBuf::from(path!("/project"))];
        let mut async_cx = cx.to_async();
        let window = open_remote_project(
            opts.clone(),
            paths.clone(),
            app_state.clone(),
            workspace::OpenOptions::default(),
            &mut async_cx,
        )
        .await
        .expect("initial open should succeed");
        executor.run_until_parked();

        let stale = window
            .update(cx, |multi_workspace, window, cx| {
                let workspace = multi_workspace.workspace().clone();
                workspace.update(cx, |workspace, cx| {
                    let item = cx.new(|cx| {
                        workspace::item::test::TestItem::new(cx).with_dirty(true)
                    });
                    workspace.add_item_to_active_pane(Box::new(item), None, true, window, cx);
                    workspace
                        .project()
                        .read(cx)
                        .remote_client()
                        .expect("should have remote client")
                        .update(cx, |client, cx| client.force_server_not_running(cx));
                });
                workspace
            })
            .unwrap();
        executor.run_until_parked();
        let saved_workspace = stale.read_with(cx, |workspace, _| workspace.database_id());
        assert!(saved_workspace.is_some());

        let (server_session_2, connect_guard_2) =
            RemoteClient::fake_server_with_opts(&opts, cx, server_cx);
        let _server_2 = start_server(server_session_2, server_cx);
        drop(connect_guard_2);
        open_remote_project(
            opts,
            paths,
            app_state,
            workspace::OpenOptions {
                requesting_window: Some(window),
                ..Default::default()
            },
            &mut async_cx,
        )
        .await
        .expect("reconnect should succeed");
        executor.run_until_parked();

        window
            .update(cx, |multi_workspace, _, cx| {
                let replacement = multi_workspace.workspace().clone();
                assert_ne!(replacement, stale);
                assert!(multi_workspace.workspaces().any(|workspace| *workspace == stale));
                assert_eq!(replacement.read(cx).database_id(), saved_workspace);
                assert_eq!(stale.read(cx).database_id(), None);
            })
            .unwrap();
    }

    /// An open of the project anew from elsewhere, as the Claude sidebar's,
    /// while the project's Disconnected overlay shows: the overlay would
    /// refuse the connection prompt, so it goes first, and the project opens.
    #[gpui::test]
    async fn test_an_open_while_the_disconnected_overlay_shows(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        let app_state = init_test(cx);
        let executor = cx.executor();
        cx.update(|cx| release_channel::init(semver::Version::new(0, 0, 0), cx));
        server_cx.update(|cx| release_channel::init(semver::Version::new(0, 0, 0), cx));

        let remote_fs = FakeFs::new(server_cx.executor());
        remote_fs
            .insert_tree(path!("/project"), json!({ "main.rs": "fn main() {}" }))
            .await;
        server_cx.update(HeadlessProject::init);
        let start_server = |session, server_cx: &mut TestAppContext| {
            server_cx.new(|cx| {
                HeadlessProject::new(
                    HeadlessAppState {
                        session,
                        fs: remote_fs.clone(),
                        http_client: Arc::new(BlockedHttpClient),
                        node_runtime: NodeRuntime::unavailable(),
                        languages: Arc::new(language::LanguageRegistry::new(
                            cx.background_executor().clone(),
                        )),
                        extension_host_proxy: Arc::new(ExtensionHostProxy::new()),
                        startup_time: std::time::Instant::now(),
                    },
                    false,
                    cx,
                )
            })
        };

        let (opts, server_session, connect_guard) = RemoteClient::fake_server(cx, server_cx);
        let _server = start_server(server_session, server_cx);
        drop(connect_guard);
        let paths = vec![PathBuf::from(path!("/project"))];
        let mut async_cx = cx.to_async();
        let window = open_remote_project(
            opts.clone(),
            paths.clone(),
            app_state.clone(),
            workspace::OpenOptions::default(),
            &mut async_cx,
        )
        .await
        .expect("initial open should succeed");
        executor.run_until_parked();
        let workspace = window
            .read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone())
            .unwrap();

        // The server exits while the window is in the background, so the
        // overlay doesn't reopen the project by itself.
        VisualTestContext::from_window(window.into(), cx).deactivate_window();
        workspace.update(cx, |workspace, cx| {
            let client = workspace.project().read(cx).remote_client().unwrap();
            client.update(cx, |client, cx| client.force_server_not_running(cx));
        });
        executor.run_until_parked();
        assert!(workspace.read_with(cx, |workspace, cx| {
            workspace.active_modal::<DisconnectedOverlay>(cx).is_some()
        }));

        let (server_session, connect_guard) =
            RemoteClient::fake_server_with_opts(&opts, cx, server_cx);
        let _server = start_server(server_session, server_cx);
        drop(connect_guard);
        open_remote_project(
            opts,
            paths,
            app_state,
            workspace::OpenOptions {
                requesting_window: Some(window),
                ..Default::default()
            },
            &mut async_cx,
        )
        .await
        .unwrap();
        executor.run_until_parked();

        let reopened = window
            .read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone())
            .unwrap();
        assert_ne!(reopened, workspace, "the project opened anew");
        assert!(reopened.read_with(cx, |workspace, cx| {
            workspace.project().read(cx).remote_connection_state(cx)
                == Some(remote::ConnectionState::Connected)
        }));
    }

    /// Such an open that gives up, as on Cancel after a failed connection,
    /// brings the overlay back, so the project still has its Reconnect.
    #[gpui::test]
    async fn test_the_overlay_comes_back_when_the_open_gives_up(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        let app_state = init_test(cx);
        let executor = cx.executor();
        cx.update(|cx| release_channel::init(semver::Version::new(0, 0, 0), cx));
        server_cx.update(|cx| release_channel::init(semver::Version::new(0, 0, 0), cx));

        let remote_fs = FakeFs::new(server_cx.executor());
        remote_fs
            .insert_tree(path!("/project"), json!({ "main.rs": "fn main() {}" }))
            .await;
        server_cx.update(HeadlessProject::init);
        let (opts, server_session, connect_guard) = RemoteClient::fake_server(cx, server_cx);
        let _server = server_cx.new(|cx| {
            HeadlessProject::new(
                HeadlessAppState {
                    session: server_session,
                    fs: remote_fs.clone(),
                    http_client: Arc::new(BlockedHttpClient),
                    node_runtime: NodeRuntime::unavailable(),
                    languages: Arc::new(language::LanguageRegistry::new(
                        cx.background_executor().clone(),
                    )),
                    extension_host_proxy: Arc::new(ExtensionHostProxy::new()),
                    startup_time: std::time::Instant::now(),
                },
                false,
                cx,
            )
        });
        drop(connect_guard);
        let paths = vec![PathBuf::from(path!("/project"))];
        let mut async_cx = cx.to_async();
        let window = open_remote_project(
            opts.clone(),
            paths.clone(),
            app_state.clone(),
            workspace::OpenOptions::default(),
            &mut async_cx,
        )
        .await
        .expect("initial open should succeed");
        executor.run_until_parked();
        let workspace = window
            .read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone())
            .unwrap();
        let cx = &mut VisualTestContext::from_window(window.into(), cx);
        cx.deactivate_window();
        workspace.update(cx, |workspace, cx| {
            let client = workspace.project().read(cx).remote_client().unwrap();
            client.update(cx, |client, cx| client.force_server_not_running(cx));
        });
        cx.run_until_parked();
        let shows_overlay = |cx: &mut VisualTestContext| {
            workspace.read_with(cx, |workspace, cx| {
                workspace.active_modal::<DisconnectedOverlay>(cx).is_some()
            })
        };
        assert!(shows_overlay(cx));

        // No server answers this time.
        let open = cx.update(|_, cx| {
            cx.spawn(async move |cx| {
                open_remote_project(
                    opts,
                    paths,
                    app_state,
                    workspace::OpenOptions {
                        requesting_window: Some(window),
                        ..Default::default()
                    },
                    cx,
                )
                .await
            })
        });
        cx.run_until_parked();
        assert!(!shows_overlay(cx));
        cx.simulate_prompt_answer("Cancel");
        open.await.unwrap();
        cx.run_until_parked();
        assert!(shows_overlay(cx), "the overlay is back");
    }

    /// The overlay's own Reconnect that gives up, as on Cancel after a
    /// failed connection, brings the overlay back too.
    #[gpui::test]
    async fn test_the_overlay_comes_back_when_its_reconnect_gives_up(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        let app_state = init_test(cx);
        let executor = cx.executor();
        cx.update(|cx| release_channel::init(semver::Version::new(0, 0, 0), cx));
        server_cx.update(|cx| release_channel::init(semver::Version::new(0, 0, 0), cx));

        let remote_fs = FakeFs::new(server_cx.executor());
        remote_fs
            .insert_tree(path!("/project"), json!({ "main.rs": "fn main() {}" }))
            .await;
        server_cx.update(HeadlessProject::init);
        let (opts, server_session, connect_guard) = RemoteClient::fake_server(cx, server_cx);
        let _server = server_cx.new(|cx| {
            HeadlessProject::new(
                HeadlessAppState {
                    session: server_session,
                    fs: remote_fs.clone(),
                    http_client: Arc::new(BlockedHttpClient),
                    node_runtime: NodeRuntime::unavailable(),
                    languages: Arc::new(language::LanguageRegistry::new(
                        cx.background_executor().clone(),
                    )),
                    extension_host_proxy: Arc::new(ExtensionHostProxy::new()),
                    startup_time: std::time::Instant::now(),
                },
                false,
                cx,
            )
        });
        drop(connect_guard);
        let paths = vec![PathBuf::from(path!("/project"))];
        let mut async_cx = cx.to_async();
        let window = open_remote_project(
            opts.clone(),
            paths.clone(),
            app_state.clone(),
            workspace::OpenOptions::default(),
            &mut async_cx,
        )
        .await
        .expect("initial open should succeed");
        executor.run_until_parked();
        let workspace = window
            .read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone())
            .unwrap();
        let cx = &mut VisualTestContext::from_window(window.into(), cx);
        cx.deactivate_window();
        workspace.update(cx, |workspace, cx| {
            let client = workspace.project().read(cx).remote_client().unwrap();
            client.update(cx, |client, cx| client.force_server_not_running(cx));
        });
        cx.run_until_parked();
        let overlay = |cx: &mut VisualTestContext| {
            workspace.read_with(cx, |workspace, cx| workspace.active_modal::<DisconnectedOverlay>(cx))
        };
        let shown = overlay(cx).expect("the overlay shows");
        // No server answers this time.
        shown.update_in(cx, |overlay, window, cx| overlay.reconnect(window, cx));
        cx.run_until_parked();
        assert!(overlay(cx).is_none());
        cx.simulate_prompt_answer("Cancel");
        cx.run_until_parked();
        assert!(overlay(cx).is_some(), "the overlay is back");
    }

    /// Opening anew a project in the back of the window, whose server is
    /// gone, that gives up: the project you were in comes back in front,
    /// and the overlay of the other one doesn't take its keys.
    #[gpui::test]
    async fn test_a_cancelled_open_of_a_project_in_the_back_keeps_the_front_one(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        let app_state = init_test(cx);
        let executor = cx.executor();
        cx.update(|cx| release_channel::init(semver::Version::new(0, 0, 0), cx));
        server_cx.update(|cx| release_channel::init(semver::Version::new(0, 0, 0), cx));

        let remote_fs = FakeFs::new(server_cx.executor());
        remote_fs
            .insert_tree(path!("/project"), json!({ "main.rs": "fn main() {}" }))
            .await;
        server_cx.update(HeadlessProject::init);
        let (opts, server_session, connect_guard) = RemoteClient::fake_server(cx, server_cx);
        let _server = server_cx.new(|cx| {
            HeadlessProject::new(
                HeadlessAppState {
                    session: server_session,
                    fs: remote_fs.clone(),
                    http_client: Arc::new(BlockedHttpClient),
                    node_runtime: NodeRuntime::unavailable(),
                    languages: Arc::new(language::LanguageRegistry::new(
                        cx.background_executor().clone(),
                    )),
                    extension_host_proxy: Arc::new(ExtensionHostProxy::new()),
                    startup_time: std::time::Instant::now(),
                },
                false,
                cx,
            )
        });
        drop(connect_guard);
        let paths = vec![PathBuf::from(path!("/project"))];
        let mut async_cx = cx.to_async();
        let window = open_remote_project(
            opts.clone(),
            paths.clone(),
            app_state.clone(),
            workspace::OpenOptions::default(),
            &mut async_cx,
        )
        .await
        .expect("initial open should succeed");
        executor.run_until_parked();
        let stale = window
            .read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone())
            .unwrap();
        let local = project::Project::test(app_state.fs.clone(), [], cx).await;
        let cx = &mut VisualTestContext::from_window(window.into(), cx);
        let front = window
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.test_add_workspace(local, window, cx)
            })
            .unwrap();
        cx.deactivate_window();
        stale.update(cx, |workspace, cx| {
            let client = workspace.project().read(cx).remote_client().unwrap();
            client.update(cx, |client, cx| client.force_server_not_running(cx));
        });
        cx.run_until_parked();

        // No server answers this time.
        let open = cx.update(|_, cx| {
            cx.spawn(async move |cx| {
                open_remote_project(
                    opts,
                    paths,
                    app_state,
                    workspace::OpenOptions {
                        requesting_window: Some(window),
                        ..Default::default()
                    },
                    cx,
                )
                .await
            })
        });
        cx.run_until_parked();
        cx.simulate_prompt_answer("Cancel");
        open.await.unwrap();
        cx.run_until_parked();
        let in_front = window
            .read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone())
            .unwrap();
        assert_eq!(in_front, front, "the project you were in is in front again");
        let overlay = stale
            .read_with(cx, |workspace, cx| workspace.active_modal::<DisconnectedOverlay>(cx))
            .expect("the overlay is back");
        let (overlay_has_keys, front_has_keys) = cx.update(|window, cx| {
            (
                window.focused(cx) == Some(overlay.focus_handle(cx)),
                front.read(cx).focus_handle(cx).contains_focused(window, cx),
            )
        });
        assert!(!overlay_has_keys, "the overlay in the back has no keys");
        assert!(front_has_keys, "the project in front has the keys");
    }

    /// The same, while you went to a third project meanwhile: you stay
    /// there.
    #[gpui::test]
    async fn test_a_cancelled_open_leaves_you_in_the_project_you_went_to(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        let app_state = init_test(cx);
        let executor = cx.executor();
        cx.update(|cx| release_channel::init(semver::Version::new(0, 0, 0), cx));
        server_cx.update(|cx| release_channel::init(semver::Version::new(0, 0, 0), cx));

        let remote_fs = FakeFs::new(server_cx.executor());
        remote_fs
            .insert_tree(path!("/project"), json!({ "main.rs": "fn main() {}" }))
            .await;
        server_cx.update(HeadlessProject::init);
        let (opts, server_session, connect_guard) = RemoteClient::fake_server(cx, server_cx);
        let _server = server_cx.new(|cx| {
            HeadlessProject::new(
                HeadlessAppState {
                    session: server_session,
                    fs: remote_fs.clone(),
                    http_client: Arc::new(BlockedHttpClient),
                    node_runtime: NodeRuntime::unavailable(),
                    languages: Arc::new(language::LanguageRegistry::new(
                        cx.background_executor().clone(),
                    )),
                    extension_host_proxy: Arc::new(ExtensionHostProxy::new()),
                    startup_time: std::time::Instant::now(),
                },
                false,
                cx,
            )
        });
        drop(connect_guard);
        let paths = vec![PathBuf::from(path!("/project"))];
        let mut async_cx = cx.to_async();
        let window = open_remote_project(
            opts.clone(),
            paths.clone(),
            app_state.clone(),
            workspace::OpenOptions::default(),
            &mut async_cx,
        )
        .await
        .expect("initial open should succeed");
        executor.run_until_parked();
        let stale = window
            .read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone())
            .unwrap();
        let fs = app_state.fs.clone();
        let local = project::Project::test(fs.clone(), [], cx).await;
        let cx = &mut VisualTestContext::from_window(window.into(), cx);
        window
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.test_add_workspace(local, window, cx)
            })
            .unwrap();
        cx.deactivate_window();
        stale.update(cx, |workspace, cx| {
            let client = workspace.project().read(cx).remote_client().unwrap();
            client.update(cx, |client, cx| client.force_server_not_running(cx));
        });
        cx.run_until_parked();

        // No server answers this time.
        let open = cx.update(|_, cx| {
            cx.spawn(async move |cx| {
                open_remote_project(
                    opts,
                    paths,
                    app_state,
                    workspace::OpenOptions {
                        requesting_window: Some(window),
                        ..Default::default()
                    },
                    cx,
                )
                .await
            })
        });
        cx.run_until_parked();
        let third = project::Project::test(fs.clone(), [], cx).await;
        let went_to = window
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.test_add_workspace(third, window, cx)
            })
            .unwrap();
        cx.run_until_parked();
        cx.simulate_prompt_answer("Cancel");
        open.await.unwrap();
        cx.run_until_parked();
        let in_front = window
            .read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone())
            .unwrap();
        assert_eq!(in_front, went_to, "the project you went to stays in front");
        let overlay = stale
            .read_with(cx, |workspace, cx| workspace.active_modal::<DisconnectedOverlay>(cx))
            .expect("the overlay is back");
        let (overlay_has_keys, front_has_keys) = cx.update(|window, cx| {
            (
                window.focused(cx) == Some(overlay.focus_handle(cx)),
                went_to.read(cx).focus_handle(cx).contains_focused(window, cx),
            )
        });
        assert!(!overlay_has_keys, "the overlay in the back has no keys");
        assert!(front_has_keys, "the project in front has the keys");
    }

    #[gpui::test]
    async fn test_reopens_by_itself_when_server_exits(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        let app_state = init_test(cx);
        let executor = cx.executor();
        cx.update(|cx| release_channel::init(semver::Version::new(0, 0, 0), cx));
        server_cx.update(|cx| release_channel::init(semver::Version::new(0, 0, 0), cx));

        let remote_fs = FakeFs::new(server_cx.executor());
        remote_fs
            .insert_tree(path!("/project"), json!({ "main.rs": "fn main() {}" }))
            .await;
        server_cx.update(HeadlessProject::init);
        let start_server = |session, server_cx: &mut TestAppContext| {
            server_cx.new(|cx| {
                HeadlessProject::new(
                    HeadlessAppState {
                        session,
                        fs: remote_fs.clone(),
                        http_client: Arc::new(BlockedHttpClient),
                        node_runtime: NodeRuntime::unavailable(),
                        languages: Arc::new(language::LanguageRegistry::new(
                            cx.background_executor().clone(),
                        )),
                        extension_host_proxy: Arc::new(ExtensionHostProxy::new()),
                        startup_time: std::time::Instant::now(),
                    },
                    false,
                    cx,
                )
            })
        };

        let (opts, server_session, connect_guard) = RemoteClient::fake_server(cx, server_cx);
        let _server = start_server(server_session, server_cx);
        drop(connect_guard);
        let mut async_cx = cx.to_async();
        let window = open_remote_project(
            opts.clone(),
            vec![PathBuf::from(path!("/project"))],
            app_state,
            workspace::OpenOptions::default(),
            &mut async_cx,
        )
        .await
        .expect("initial open should succeed");
        executor.run_until_parked();

        let workspace = window
            .read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone())
            .unwrap();
        let editor = window
            .update(cx, |_, window, cx| {
                workspace.update(cx, |workspace, cx| {
                    let worktree_id = workspace
                        .project()
                        .read(cx)
                        .worktrees(cx)
                        .next()
                        .unwrap()
                        .read(cx)
                        .id();
                    workspace.open_path(
                        (worktree_id, util::rel_path::rel_path("main.rs")),
                        None,
                        true,
                        window,
                        cx,
                    )
                })
            })
            .unwrap()
            .await
            .unwrap()
            .downcast::<editor::Editor>()
            .unwrap();
        window
            .update(cx, |_, window, cx| {
                editor.update(cx, |editor, cx| editor.insert("// unsaved\n", window, cx))
            })
            .unwrap();
        executor.advance_clock(Duration::from_secs(1));
        executor.run_until_parked();

        // The server exits while the window is in the background, so the
        // project stays as it is.
        VisualTestContext::from_window(window.into(), cx).deactivate_window();
        let (server_session, connect_guard) =
            RemoteClient::fake_server_with_opts(&opts, cx, server_cx);
        let _server = start_server(server_session, server_cx);
        drop(connect_guard);
        workspace.update(cx, |workspace, cx| {
            let client = workspace.project().read(cx).remote_client().unwrap();
            client.update(cx, |client, cx| client.force_server_not_running(cx));
        });
        executor.advance_clock(Duration::from_secs(10));
        executor.run_until_parked();
        let current_workspace = |cx: &TestAppContext| {
            window
                .read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone())
                .unwrap()
        };
        assert_eq!(current_workspace(cx), workspace);
        assert!(workspace.read_with(cx, |workspace, cx| {
            workspace.active_modal::<DisconnectedOverlay>(cx).is_some()
        }));

        // Back in front, the project is opened again, with the unsaved change.
        window
            .update(cx, |_, window, _| window.activate_window())
            .unwrap();
        executor.advance_clock(Duration::from_secs(3));
        executor.run_until_parked();
        let reopened = current_workspace(cx);
        assert_ne!(reopened, workspace);
        let (is_connected, text) = reopened.read_with(cx, |workspace, cx| {
            let project = workspace.project().read(cx);
            let text = workspace
                .active_item_as::<editor::Editor>(cx)
                .map(|editor| editor.read(cx).text(cx));
            (
                project.remote_connection_state(cx) == Some(remote::ConnectionState::Connected),
                text,
            )
        });
        assert!(is_connected);
        assert_eq!(text.as_deref(), Some("// unsaved\nfn main() {}"));
        // The project whose server exited is gone from the window.
        let old_still_there = window
            .read_with(cx, |multi_workspace, _| {
                multi_workspace.workspaces().any(|held| *held == workspace)
            })
            .unwrap();
        assert!(!old_still_there);
    }

    fn init_test(cx: &mut TestAppContext) -> Arc<AppState> {
        cx.update(|cx| {
            // Tests running at once would share one database otherwise, and
            // see each other's saved workspaces.
            cx.set_global(db::AppDatabase::test_new());
            let state = AppState::test(cx);
            crate::init(cx);
            editor::init(cx);
            state
        })
    }
}
