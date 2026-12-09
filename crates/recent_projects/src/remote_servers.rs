use crate::{
    remote_connections::{
        Connection, RemoteConnectionModal, RemoteConnectionPrompt, RemoteSettings, SshConnection,
        SshConnectionHeader, connect, determine_paths_with_positions, open_remote_project,
    },
    ssh_config::parse_ssh_config_hosts,
};
mod browser;
mod filter;

use anyhow::Context as _;
use browser::{CachedDir, ConnectionStatus, ListingCache, ServerBrowser};
use chrono::{DateTime, Utc};
use dev_container::{
    DevContainerConfig, DevContainerContext, find_devcontainer_configs,
    start_dev_container_with_config,
};
use editor::{Editor, EditorEvent, MultiBufferOffset};
use extension_host::ExtensionStore;
use filter::{FilterData, FilteredServer};
use futures::{FutureExt, StreamExt as _, channel::oneshot, future::Shared};
use gpui::{
    Action, AnyElement, AnyWindowHandle, App, ClickEvent, ClipboardItem, Context, DismissEvent,
    Entity, EventEmitter, FocusHandle, Focusable, PromptLevel, ScrollHandle, Subscription, Task,
    TaskExt, WeakEntity, Window, actions,
};
use log::{debug, info};
use open_path_prompt::OpenPathDelegate;
use paths::{global_ssh_config_file, user_ssh_config_file};
use picker::{Picker, PickerDelegate};
use project::{DirectoryLister, Fs, Project};
use remote::{
    RemoteClient, RemoteConnectionOptions, SshConnectionOptions, WslConnectionOptions,
    remote_client::{ConnectionIdentifier, Interactive},
};
use settings::{
    RemoteProject, RemoteSettingsContent, Settings as _, SettingsStore, update_settings_file,
    watch_config_file,
};
use std::{
    borrow::Cow,
    collections::{BTreeSet, HashMap, HashSet},
    path::PathBuf,
    sync::{Arc, atomic::AtomicBool},
    time::Duration,
};

use ui::{
    ButtonLike, CommonAnimationExt, ContextMenu, HighlightedLabel, IconButtonShape, KeyBinding,
    ListItem, ListSeparator, ModalHeader, Navigable, NavigableEntry, PopoverMenu, Tooltip,
    prelude::*,
};
use util::{
    ResultExt,
    paths::{PathStyle, RemotePathBuf},
    rel_path::RelPath,
};
use workspace::{
    AppState, DismissDecision, ModalView, MultiWorkspace, OpenLog, OpenOptions,
    SerializedWorkspaceLocation, Toast, Workspace, WorkspaceDb,
    notifications::{DetachAndPromptErr, NotificationId},
    open_remote_project_with_existing_connection,
};

pub struct RemoteServerProjects {
    mode: Mode,
    focus_handle: FocusHandle,
    workspace: WeakEntity<Workspace>,
    retained_connections: Vec<Entity<RemoteClient>>,
    ssh_config_updates: Task<()>,
    ssh_config_servers: BTreeSet<SharedString>,
    create_new_window: bool,
    dev_container_picker: Option<Entity<Picker<DevContainerPickerDelegate>>>,
    _subscriptions: Vec<Subscription>,
    allow_dismissal: bool,
    query_editor: Entity<Editor>,
    state: DefaultState,
    selected_server: usize,
    pane_focus: PaneFocus,
    selected_row: usize,
    /// Paths of the selected entry, so the selection follows the entry when
    /// status rows appear or disappear above it.
    selected_paths: Option<Vec<String>>,
    browsers: HashMap<String, ServerBrowser>,
    cache: ListingCache,
    recent_times: HashMap<(String, Vec<String>), DateTime<Utc>>,
    new_folder: Option<Entity<Editor>>,
    list_scroll_handle: ScrollHandle,
    window_handle: AnyWindowHandle,
    /// Remote projects open in any window, refreshed outside of rendering
    /// because window roots can't be read while they render.
    open_projects: Vec<OpenProject>,
    filter_task: Task<()>,
    auto_connect_task: Task<()>,
    /// Server to select once settings catch up, after adding one.
    pending_select_key: Option<String>,
    _recent_times_task: Task<()>,
}

struct CreateRemoteServer {
    address_editor: Entity<Editor>,
    address_error: Option<SharedString>,
    ssh_prompt: Option<Entity<RemoteConnectionPrompt>>,
    _creating: Option<Task<Option<()>>>,
}

impl CreateRemoteServer {
    fn new(window: &mut Window, cx: &mut App) -> Self {
        let address_editor = cx.new(|cx| Editor::single_line(window, cx));
        address_editor.update(cx, |this, cx| {
            this.focus_handle(cx).focus(window, cx);
        });
        Self {
            address_editor,
            address_error: None,
            ssh_prompt: None,
            _creating: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum DevContainerCreationProgress {
    SelectingConfig,
    Creating,
    Error(String),
}

#[derive(Clone)]
struct CreateRemoteDevContainer {
    view_logs_entry: NavigableEntry,
    back_entry: NavigableEntry,
    progress: DevContainerCreationProgress,
}

impl CreateRemoteDevContainer {
    fn new(progress: DevContainerCreationProgress, cx: &mut Context<RemoteServerProjects>) -> Self {
        let view_logs_entry = NavigableEntry::focusable(cx);
        let back_entry = NavigableEntry::focusable(cx);
        Self {
            view_logs_entry,
            back_entry,
            progress,
        }
    }
}

#[cfg(target_os = "windows")]
struct AddWslDistro {
    picker: Entity<Picker<crate::wsl_picker::WslPickerDelegate>>,
    connection_prompt: Option<Entity<RemoteConnectionPrompt>>,
    _creating: Option<Task<()>>,
}

#[cfg(target_os = "windows")]
impl AddWslDistro {
    fn new(window: &mut Window, cx: &mut Context<RemoteServerProjects>) -> Self {
        use crate::wsl_picker::{WslDistroSelected, WslPickerDelegate, WslPickerDismissed};

        let delegate = WslPickerDelegate::new();
        let picker = cx.new(|cx| Picker::uniform_list(delegate, window, cx).embedded());

        cx.subscribe_in(
            &picker,
            window,
            |this, _, _: &WslDistroSelected, window, cx| {
                this.confirm(&menu::Confirm, window, cx);
            },
        )
        .detach();

        cx.subscribe_in(
            &picker,
            window,
            |this, _, _: &WslPickerDismissed, window, cx| {
                this.cancel(&menu::Cancel, window, cx);
            },
        )
        .detach();

        AddWslDistro {
            picker,
            connection_prompt: None,
            _creating: None,
        }
    }
}

enum ProjectPickerData {
    Ssh {
        connection_string: SharedString,
        nickname: Option<SharedString>,
    },
    Wsl {
        distro_name: SharedString,
    },
}

struct ProjectPicker {
    data: ProjectPickerData,
    picker: Entity<Picker<OpenPathDelegate>>,
    _path_task: Shared<Task<Option<()>>>,
}

struct EditNicknameState {
    index: SshServerIndex,
    editor: Entity<Editor>,
}

struct DevContainerPickerDelegate {
    selected_index: usize,
    candidates: Vec<DevContainerConfig>,
    matching_candidates: Vec<DevContainerConfig>,
    parent_modal: WeakEntity<RemoteServerProjects>,
}
impl DevContainerPickerDelegate {
    fn new(
        candidates: Vec<DevContainerConfig>,
        parent_modal: WeakEntity<RemoteServerProjects>,
    ) -> Self {
        Self {
            selected_index: 0,
            matching_candidates: candidates.clone(),
            candidates,
            parent_modal,
        }
    }
}

impl PickerDelegate for DevContainerPickerDelegate {
    type ListItem = AnyElement;

    fn name() -> &'static str {
        "remote dev container picker"
    }

    fn match_count(&self) -> usize {
        self.matching_candidates.len()
    }

    fn selected_index(&self) -> usize {
        self.selected_index
    }

    fn set_selected_index(
        &mut self,
        ix: usize,
        _window: &mut Window,
        _cx: &mut Context<Picker<Self>>,
    ) {
        self.selected_index = ix;
    }

    fn placeholder_text(&self, _window: &mut Window, _cx: &mut App) -> Arc<str> {
        "Select Dev Container Configuration".into()
    }

    fn update_matches(
        &mut self,
        query: String,
        _window: &mut Window,
        _cx: &mut Context<Picker<Self>>,
    ) -> Task<()> {
        let query_lower = query.to_lowercase();
        self.matching_candidates = self
            .candidates
            .iter()
            .filter(|c| {
                c.name.to_lowercase().contains(&query_lower)
                    || c.config_path
                        .to_string_lossy()
                        .to_lowercase()
                        .contains(&query_lower)
            })
            .cloned()
            .collect();

        self.selected_index = std::cmp::min(
            self.selected_index,
            self.matching_candidates.len().saturating_sub(1),
        );

        Task::ready(())
    }

    fn confirm(&mut self, secondary: bool, window: &mut Window, cx: &mut Context<Picker<Self>>) {
        let selected_config = self.matching_candidates.get(self.selected_index).cloned();
        self.parent_modal
            .update(cx, move |modal, cx| {
                if secondary {
                    modal.edit_in_dev_container_json(selected_config.clone(), window, cx);
                } else if let Some((app_state, context)) = modal
                    .workspace
                    .read_with(cx, |workspace, cx| {
                        let app_state = workspace.app_state().clone();
                        let context = DevContainerContext::from_workspace(workspace, cx)?;
                        Some((app_state, context))
                    })
                    .ok()
                    .flatten()
                {
                    modal.open_dev_container(selected_config, app_state, context, window, cx);
                    modal.view_in_progress_dev_container(window, cx);
                } else {
                    log::error!("No active project directory for Dev Container");
                }
            })
            .ok();
    }

    fn dismissed(&mut self, window: &mut Window, cx: &mut Context<Picker<Self>>) {
        self.parent_modal
            .update(cx, |modal, cx| {
                modal.cancel(&menu::Cancel, window, cx);
            })
            .ok();
    }

    fn render_match(
        &self,
        ix: usize,
        selected: bool,
        _window: &mut Window,
        _cx: &mut Context<Picker<Self>>,
    ) -> Option<Self::ListItem> {
        let candidate = self.matching_candidates.get(ix)?;
        let config_path = candidate.config_path.display().to_string();
        Some(
            ListItem::new(SharedString::from(format!("li-devcontainer-config-{}", ix)))
                .inset(true)
                .spacing(ui::ListItemSpacing::Sparse)
                .toggle_state(selected)
                .start_slot(Icon::new(IconName::FileToml).color(Color::Muted))
                .child(
                    v_flex().child(Label::new(candidate.name.clone())).child(
                        Label::new(config_path)
                            .size(ui::LabelSize::Small)
                            .color(Color::Muted),
                    ),
                )
                .into_any_element(),
        )
    }

    fn render_footer(
        &self,
        _window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Option<AnyElement> {
        Some(
            h_flex()
                .w_full()
                .p_1p5()
                .gap_1()
                .justify_start()
                .border_t_1()
                .border_color(cx.theme().colors().border_variant)
                .child(
                    Button::new("run-action", "Start Dev Container")
                        .key_binding(
                            KeyBinding::for_action(&menu::Confirm, cx)
                                .map(|kb| kb.size(rems_from_px(12_f32))),
                        )
                        .on_click(|_, window, cx| {
                            window.dispatch_action(menu::Confirm.boxed_clone(), cx)
                        }),
                )
                .child(
                    Button::new("run-action-secondary", "Open devcontainer.json")
                        .key_binding(
                            KeyBinding::for_action(&menu::SecondaryConfirm, cx)
                                .map(|kb| kb.size(rems_from_px(12_f32))),
                        )
                        .on_click(|_, window, cx| {
                            window.dispatch_action(menu::SecondaryConfirm.boxed_clone(), cx)
                        }),
                )
                .into_any_element(),
        )
    }
}

impl EditNicknameState {
    fn new(index: SshServerIndex, window: &mut Window, cx: &mut App) -> Self {
        let this = Self {
            index,
            editor: cx.new(|cx| Editor::single_line(window, cx)),
        };
        let starting_text = RemoteSettings::get_global(cx)
            .ssh_connections()
            .nth(index.0)
            .and_then(|state| state.nickname)
            .filter(|text| !text.is_empty());
        this.editor.update(cx, |this, cx| {
            this.set_placeholder_text("Add a nickname for this server", window, cx);
            if let Some(starting_text) = starting_text {
                this.set_text(starting_text, window, cx);
            }
        });
        this.editor.focus_handle(cx).focus(window, cx);
        this
    }
}

impl Focusable for ProjectPicker {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.picker.focus_handle(cx)
    }
}

impl ProjectPicker {
    fn new(
        create_new_window: bool,
        index: ServerIndex,
        connection: RemoteConnectionOptions,
        project: Entity<Project>,
        home_dir: RemotePathBuf,
        workspace: WeakEntity<Workspace>,
        window: &mut Window,
        cx: &mut Context<RemoteServerProjects>,
    ) -> Entity<Self> {
        let (tx, rx) = oneshot::channel();
        let lister = project::DirectoryLister::Project(project.clone());
        let delegate = open_path_prompt::OpenPathDelegate::new(tx, lister, false, cx)
            .show_hidden()
            .directories_only()
            .with_footer(Arc::new(|_, cx| {
                Some(
                    h_flex()
                        .w_full()
                        .p_1p5()
                        .gap_1()
                        .border_t_1()
                        .border_color(cx.theme().colors().border_variant)
                        .child(
                            Label::new("Tab enters a folder")
                                .size(LabelSize::Small)
                                .color(Color::Muted)
                                .ml_1(),
                        )
                        .child(div().flex_1())
                        .child(
                            Button::new("open-listed-folder", "Open This Folder")
                                .key_binding(KeyBinding::for_action(&menu::SecondaryConfirm, cx))
                                .on_click(|_, window, cx| {
                                    window.dispatch_action(menu::SecondaryConfirm.boxed_clone(), cx)
                                }),
                        )
                        .child(
                            Button::new("open-selected-folder", "Open Selected")
                                .key_binding(KeyBinding::for_action(&menu::Confirm, cx))
                                .on_click(|_, window, cx| {
                                    window.dispatch_action(menu::Confirm.boxed_clone(), cx)
                                }),
                        )
                        .into_any_element(),
                )
            }));

        let picker = cx.new(|cx| {
            let picker = Picker::uniform_list(delegate, window, cx).embedded();
            picker.set_query(&home_dir.to_string(), window, cx);
            picker
        });

        let data = match &connection {
            RemoteConnectionOptions::Ssh(connection) => ProjectPickerData::Ssh {
                connection_string: connection.connection_string().into(),
                nickname: connection.nickname.clone().map(|nick| nick.into()),
            },
            RemoteConnectionOptions::Wsl(connection) => ProjectPickerData::Wsl {
                distro_name: connection.distro_name.clone().into(),
            },
            RemoteConnectionOptions::Docker(_) => ProjectPickerData::Ssh {
                // Not implemented as a project picker at this time
                connection_string: "".into(),
                nickname: None,
            },
            #[cfg(any(test, feature = "test-support"))]
            RemoteConnectionOptions::Mock(options) => ProjectPickerData::Ssh {
                connection_string: format!("mock-{}", options.id).into(),
                nickname: None,
            },
        };
        let _path_task = cx
            .spawn_in(window, {
                let workspace = workspace;
                async move |this, cx| {
                    let Ok(Some(paths)) = rx.await else {
                        workspace
                            .update_in(cx, |workspace, window, cx| {
                                let fs = workspace.project().read(cx).fs().clone();
                                let weak = cx.entity().downgrade();
                                workspace.toggle_modal(window, cx, |window, cx| {
                                    RemoteServerProjects::new(
                                        create_new_window,
                                        fs,
                                        window,
                                        weak,
                                        cx,
                                    )
                                });
                            })
                            .log_err()?;
                        return None;
                    };

                    // The prompt's "open this directory" row leaves a trailing
                    // `/./`; saved paths should name the folder plainly.
                    let paths: Vec<PathBuf> = paths
                        .into_iter()
                        .map(|path| PathBuf::from(browser::normalize_path(&path.to_string_lossy())))
                        .collect();

                    let app_state = workspace
                        .read_with(cx, |workspace, _| workspace.app_state().clone())
                        .ok()?;

                    let remote_connection = project.read_with(cx, |project, cx| {
                        project.remote_client()?.read(cx).connection()
                    })?;

                    let (paths, paths_with_positions) =
                        determine_paths_with_positions(&remote_connection, paths).await;

                    cx.update(|_, cx| {
                        let fs = app_state.fs.clone();
                        update_settings_file(fs, cx, {
                            let paths = paths
                                .iter()
                                .map(|path| path.to_string_lossy().into_owned())
                                .collect();
                            move |settings, _| match index {
                                ServerIndex::Ssh(index) => {
                                    if let Some(server) = settings
                                        .remote
                                        .ssh_connections
                                        .as_mut()
                                        .and_then(|connections| connections.get_mut(index.0))
                                    {
                                        server.projects.insert(RemoteProject { paths });
                                    };
                                }
                                ServerIndex::Wsl(index) => {
                                    if let Some(server) = settings
                                        .remote
                                        .wsl_connections
                                        .as_mut()
                                        .and_then(|connections| connections.get_mut(index.0))
                                    {
                                        server.projects.insert(RemoteProject { paths });
                                    };
                                }
                            }
                        });
                    })
                    .log_err();

                    let window = if create_new_window {
                        let options = cx
                            .update(|_, cx| (app_state.build_window_options)(None, cx))
                            .log_err()?;
                        cx.open_window(options, |window, cx| {
                            let workspace = cx.new(|cx| {
                                telemetry::event!("SSH Project Created");
                                Workspace::new(None, project.clone(), app_state.clone(), window, cx)
                            });
                            cx.new(|cx| MultiWorkspace::new(workspace, window, cx))
                        })
                        .log_err()
                    } else {
                        cx.window_handle().downcast::<MultiWorkspace>()
                    }?;

                    let items = open_remote_project_with_existing_connection(
                        connection, project, paths, app_state, window, None, None, cx,
                    )
                    .await
                    .log_err()
                    .map(|(_workspace, items)| items);

                    if let Some(items) = items {
                        for (item, path) in items.into_iter().zip(paths_with_positions) {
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
                                            let Some(buffer) =
                                                editor.buffer().read(cx).as_singleton()
                                            else {
                                                return;
                                            };
                                            let buffer_snapshot = buffer.read(cx).snapshot();
                                            let point =
                                                buffer_snapshot.point_from_external_input(row, col);
                                            editor.go_to_singleton_buffer_point(point, window, cx);
                                        });
                                    })
                                    .ok();
                            }
                        }
                    }

                    this.update(cx, |_, cx| {
                        cx.emit(DismissEvent);
                    })
                    .ok();
                    Some(())
                }
            })
            .shared();
        cx.new(|_| Self {
            _path_task,
            picker,
            data,
        })
    }
}

impl gpui::Render for ProjectPicker {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .child(match &self.data {
                ProjectPickerData::Ssh {
                    connection_string,
                    nickname,
                } => SshConnectionHeader {
                    connection_string: connection_string.clone(),
                    paths: Default::default(),
                    nickname: nickname.clone(),
                    is_wsl: false,
                    is_devcontainer: false,
                }
                .render(window, cx),
                ProjectPickerData::Wsl { distro_name } => SshConnectionHeader {
                    connection_string: distro_name.clone(),
                    paths: Default::default(),
                    nickname: None,
                    is_wsl: true,
                    is_devcontainer: false,
                }
                .render(window, cx),
            })
            .child(
                div()
                    .border_t_1()
                    .border_color(cx.theme().colors().border_variant)
                    .child(self.picker.clone()),
            )
    }
}

#[repr(transparent)]
#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash)]
struct SshServerIndex(usize);
impl std::fmt::Display for SshServerIndex {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

#[repr(transparent)]
#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash)]
struct WslServerIndex(usize);
impl std::fmt::Display for WslServerIndex {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash)]
enum ServerIndex {
    Ssh(SshServerIndex),
    Wsl(WslServerIndex),
}
impl From<SshServerIndex> for ServerIndex {
    fn from(index: SshServerIndex) -> Self {
        Self::Ssh(index)
    }
}
impl From<WslServerIndex> for ServerIndex {
    fn from(index: WslServerIndex) -> Self {
        Self::Wsl(index)
    }
}

#[derive(Clone)]
struct ProjectEntry {
    project: RemoteProject,
}

#[derive(Clone)]
enum RemoteEntry {
    Project {
        projects: Vec<ProjectEntry>,
        connection: Connection,
        index: ServerIndex,
    },
    SshConfig {
        host: SharedString,
    },
}

impl RemoteEntry {
    fn display_host(&self) -> &str {
        match self {
            Self::Project { connection, .. } => match connection {
                Connection::Ssh(c) => c.nickname.as_deref().unwrap_or(&c.host),
                Connection::Wsl(c) => &c.distro_name,
                Connection::DevContainer(c) => &c.name,
            },
            Self::SshConfig { host, .. } => host,
        }
    }

    /// Extra text to match against that isn't shown in the primary label.
    /// When an SSH connection has a nickname, [`display_host`] surfaces the
    /// nickname and the real host is only shown as a muted aux label, so we
    /// index the host here to keep it searchable.
    fn host_alias(&self) -> Option<&str> {
        match self {
            Self::Project {
                connection: Connection::Ssh(c),
                ..
            } if c.nickname.is_some() => Some(&c.host),
            _ => None,
        }
    }

    fn connection(&self) -> Cow<'_, Connection> {
        match self {
            Self::Project { connection, .. } => Cow::Borrowed(connection),
            Self::SshConfig { host, .. } => Cow::Owned(
                SshConnection {
                    host: host.to_string(),
                    ..SshConnection::default()
                }
                .into(),
            ),
        }
    }
}

#[derive(Clone)]
struct DefaultState {
    servers: Vec<RemoteEntry>,
    /// `None` when no filter is active; `Some` carries the fuzzy match results
    /// (server/project indices plus highlight positions) sorted by score.
    filtered_servers: Option<Vec<FilteredServer>>,
    filter_data: Arc<FilterData>,
}

impl DefaultState {
    fn new(ssh_config_servers: &BTreeSet<SharedString>, cx: &mut App) -> Self {
        let ssh_settings = RemoteSettings::get_global(cx);
        let read_ssh_config = ssh_settings.read_ssh_config;

        let ssh_servers = ssh_settings
            .ssh_connections()
            .enumerate()
            .map(|(index, connection)| {
                let projects = connection
                    .projects
                    .iter()
                    .map(|project| ProjectEntry {
                        project: project.clone(),
                    })
                    .collect();
                RemoteEntry::Project {
                    projects,
                    index: ServerIndex::Ssh(SshServerIndex(index)),
                    connection: connection.into(),
                }
            });

        let wsl_servers = ssh_settings
            .wsl_connections()
            .enumerate()
            .map(|(index, connection)| {
                let projects = connection
                    .projects
                    .iter()
                    .map(|project| ProjectEntry {
                        project: project.clone(),
                    })
                    .collect();
                RemoteEntry::Project {
                    projects,
                    index: ServerIndex::Wsl(WslServerIndex(index)),
                    connection: connection.into(),
                }
            });

        let mut servers = ssh_servers.chain(wsl_servers).collect::<Vec<RemoteEntry>>();

        if read_ssh_config {
            let mut extra_servers_from_config = ssh_config_servers.clone();
            for server in &servers {
                if let RemoteEntry::Project {
                    connection: Connection::Ssh(ssh_options),
                    ..
                } = server
                {
                    extra_servers_from_config.remove(&SharedString::new(ssh_options.host.clone()));
                }
            }
            servers.extend(
                extra_servers_from_config
                    .into_iter()
                    .map(|host| RemoteEntry::SshConfig { host }),
            );
        }

        let filter_data = Arc::new(FilterData::build(&servers));
        Self {
            servers,
            filtered_servers: None,
            filter_data,
        }
    }

    fn filter_sync(&mut self, query: &str) {
        if query.is_empty() {
            self.filtered_servers = None;
            return;
        }
        self.filtered_servers = Some(filter::run_sync(&self.filter_data, query));
    }
}

#[derive(Clone)]
enum ViewServerOptionsState {
    Ssh {
        connection: SshConnectionOptions,
        server_index: SshServerIndex,
        entries: [NavigableEntry; 4],
    },
    Wsl {
        connection: WslConnectionOptions,
        server_index: WslServerIndex,
        entries: [NavigableEntry; 2],
    },
}

impl ViewServerOptionsState {
    fn entries(&self) -> &[NavigableEntry] {
        match self {
            Self::Ssh { entries, .. } => entries,
            Self::Wsl { entries, .. } => entries,
        }
    }
}

enum Mode {
    Default,
    ViewServerOptions(ViewServerOptionsState),
    EditNickname(EditNicknameState),
    ProjectPicker(Entity<ProjectPicker>),
    CreateRemoteServer(CreateRemoteServer),
    CreateRemoteDevContainer(CreateRemoteDevContainer),
    #[cfg(target_os = "windows")]
    AddWslDistro(AddWslDistro),
}

impl Mode {
    /// The default mode's server list is rebuilt from settings by
    /// [`RemoteServerProjects::refresh_servers`], so this just selects the
    /// variant and ignores its arguments.
    fn default_mode(_ssh_config_servers: &BTreeSet<SharedString>, _cx: &mut App) -> Self {
        Self::Default
    }
}

impl RemoteServerProjects {
    #[cfg(target_os = "windows")]
    pub fn wsl(
        create_new_window: bool,
        fs: Arc<dyn Fs>,
        window: &mut Window,
        workspace: WeakEntity<Workspace>,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::new_inner(
            Mode::AddWslDistro(AddWslDistro::new(window, cx)),
            create_new_window,
            fs,
            window,
            workspace,
            cx,
        )
    }

    pub fn new(
        create_new_window: bool,
        fs: Arc<dyn Fs>,
        window: &mut Window,
        workspace: WeakEntity<Workspace>,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::new_inner(
            Mode::default_mode(&BTreeSet::new(), cx),
            create_new_window,
            fs,
            window,
            workspace,
            cx,
        )
    }

    /// Creates a new RemoteServerProjects modal that opens directly in dev container creation mode.
    /// Used when suggesting dev container connection from toast notification.
    pub fn new_dev_container(
        fs: Arc<dyn Fs>,
        configs: Vec<DevContainerConfig>,
        app_state: Arc<AppState>,
        dev_container_context: Option<DevContainerContext>,
        window: &mut Window,
        workspace: WeakEntity<Workspace>,
        cx: &mut Context<Self>,
    ) -> Self {
        let initial_mode = if configs.len() > 1 {
            DevContainerCreationProgress::SelectingConfig
        } else {
            DevContainerCreationProgress::Creating
        };

        let mut this = Self::new_inner(
            Mode::CreateRemoteDevContainer(CreateRemoteDevContainer::new(initial_mode, cx)),
            false,
            fs,
            window,
            workspace,
            cx,
        );

        if configs.len() > 1 {
            let delegate = DevContainerPickerDelegate::new(configs, cx.weak_entity());
            this.dev_container_picker =
                Some(cx.new(|cx| Picker::uniform_list(delegate, window, cx).embedded()));
        } else if let Some(context) = dev_container_context {
            let config = configs.into_iter().next();
            this.open_dev_container(config, app_state, context, window, cx);
            this.view_in_progress_dev_container(window, cx);
        } else {
            log::error!("No active project directory for Dev Container");
        }

        this
    }

    pub fn popover(
        fs: Arc<dyn Fs>,
        workspace: WeakEntity<Workspace>,
        create_new_window: Option<bool>,
        window: &mut Window,
        cx: &mut App,
    ) -> Entity<Self> {
        let create_new_window =
            create_new_window.unwrap_or_else(|| crate::default_open_in_new_window(cx));
        cx.new(|cx| {
            let server = Self::new(create_new_window, fs, window, workspace, cx);
            server.focus_handle(cx).focus(window, cx);
            server
        })
    }

    fn new_inner(
        mode: Mode,
        create_new_window: bool,
        fs: Arc<dyn Fs>,
        window: &mut Window,
        workspace: WeakEntity<Workspace>,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus_handle = cx.focus_handle();
        let query_editor = cx.new(|cx| {
            let mut editor = Editor::single_line(window, cx);
            editor.set_placeholder_text("Filter folders, type a path, or search all servers…", window, cx);
            editor
        });
        let query_subscription =
            cx.subscribe_in(&query_editor, window, |this, _, event: &EditorEvent, _, cx| {
                if let EditorEvent::BufferEdited = event {
                    this.query_changed(cx);
                }
            });
        let mut read_ssh_config = RemoteSettings::get_global(cx).read_ssh_config;
        let ssh_config_updates = if read_ssh_config {
            spawn_ssh_config_watch(fs.clone(), cx)
        } else {
            Task::ready(())
        };

        let settings_subscription = cx.observe_global_in::<SettingsStore>(window, {
            let fs = fs.clone();
            move |recent_projects, window, cx| {
                let new_read_ssh_config = RemoteSettings::get_global(cx).read_ssh_config;
                if read_ssh_config != new_read_ssh_config {
                    read_ssh_config = new_read_ssh_config;
                    if read_ssh_config {
                        recent_projects.ssh_config_updates = spawn_ssh_config_watch(fs.clone(), cx);
                    } else {
                        recent_projects.ssh_config_servers.clear();
                        recent_projects.ssh_config_updates = Task::ready(());
                    }
                }
                recent_projects.refresh_open_projects(window, cx);
                recent_projects.refresh_servers(cx);
            }
        });

        let workspace_db = WorkspaceDb::global(cx);
        let recent_times_task = cx.spawn(async move |this, cx| {
            let Some(recents) = workspace_db
                .recent_project_workspaces_ungrouped(fs.as_ref())
                .await
                .log_err()
            else {
                return;
            };
            this.update(cx, |this, cx| {
                for recent in recents {
                    let SerializedWorkspaceLocation::Remote(options) = recent.location else {
                        continue;
                    };
                    let paths = recent
                        .paths
                        .paths()
                        .iter()
                        .map(|path| browser::normalize_path(&path.to_string_lossy()))
                        .collect();
                    let key = (server_key_for_options(&options), paths);
                    let newest = this.recent_times.entry(key).or_insert(recent.timestamp);
                    *newest = (*newest).max(recent.timestamp);
                }
                cx.notify();
            })
            .ok();
        });

        // The modal is constructed inside a `workspace.update`, so the workspace
        // entity can't be read here; finish the setup once construction completes.
        cx.defer_in(window, |this, window, cx| {
            this.normalize_saved_projects(cx);
            this.refresh_open_projects(window, cx);
            this.refresh_servers(cx);
            this.select_initial_server(window, cx);
        });

        Self {
            mode,
            focus_handle,
            workspace,
            retained_connections: Vec::new(),
            ssh_config_updates,
            ssh_config_servers: BTreeSet::new(),
            create_new_window,
            dev_container_picker: None,
            _subscriptions: vec![settings_subscription, query_subscription],
            allow_dismissal: true,
            query_editor,
            state: DefaultState::new(&BTreeSet::new(), cx),
            selected_server: 0,
            pane_focus: PaneFocus::Projects,
            selected_row: 0,
            selected_paths: None,
            browsers: HashMap::default(),
            cache: ListingCache::load(),
            recent_times: HashMap::default(),
            new_folder: None,
            list_scroll_handle: ScrollHandle::new(),
            window_handle: window.window_handle(),
            open_projects: Vec::new(),
            filter_task: Task::ready(()),
            auto_connect_task: Task::ready(()),
            pending_select_key: None,
            _recent_times_task: recent_times_task,
        }
    }

    fn project_picker(
        create_new_window: bool,
        index: ServerIndex,
        connection_options: remote::RemoteConnectionOptions,
        project: Entity<Project>,
        home_dir: RemotePathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
        workspace: WeakEntity<Workspace>,
    ) -> Self {
        let fs = project.read(cx).fs().clone();
        let mut this = Self::new(create_new_window, fs, window, workspace.clone(), cx);
        this.mode = Mode::ProjectPicker(ProjectPicker::new(
            create_new_window,
            index,
            connection_options,
            project,
            home_dir,
            workspace,
            window,
            cx,
        ));
        cx.notify();

        this
    }

    fn create_ssh_server(
        &mut self,
        editor: Entity<Editor>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let input = get_text(&editor, cx);
        if input.is_empty() {
            return;
        }

        let connection_options = match SshConnectionOptions::parse_command_line(&input) {
            Ok(c) => c,
            Err(e) => {
                self.mode = Mode::CreateRemoteServer(CreateRemoteServer {
                    address_editor: editor,
                    address_error: Some(format!("could not parse: {:?}", e).into()),
                    ssh_prompt: None,
                    _creating: None,
                });
                return;
            }
        };
        let ssh_prompt = cx.new(|cx| {
            RemoteConnectionPrompt::new(
                connection_options.connection_string(),
                connection_options.nickname.clone(),
                false,
                false,
                window,
                cx,
            )
        });

        // The dialog shows it on its project, where it holds the keys while
        // the host asks (see `RemoteConnectionPrompt::holds_the_keys`).
        ssh_prompt.update(cx, |prompt, _| prompt.show_on(self.workspace.clone()));
        let connection = connect(
            ConnectionIdentifier::setup(),
            RemoteConnectionOptions::Ssh(connection_options.clone()),
            ssh_prompt.clone(),
            window,
            cx,
        )
        .prompt_err("Failed to connect", window, cx, |_, _, _| None);

        let address_editor = editor.clone();
        let creating = cx.spawn_in(window, async move |this, cx| {
            match connection.await {
                Some(Some(client)) => this
                    .update_in(cx, |this, window, cx| {
                        info!("ssh server created");
                        telemetry::event!("SSH Server Created");
                        this.retained_connections.push(client);
                        this.add_ssh_server(connection_options, cx);
                        this.mode = Mode::default_mode(&this.ssh_config_servers, cx);
                        this.focus_handle(cx).focus(window, cx);
                        cx.notify()
                    })
                    .log_err(),
                _ => this
                    .update(cx, |this, cx| {
                        address_editor.update(cx, |this, _| {
                            this.set_read_only(false);
                        });
                        this.mode = Mode::CreateRemoteServer(CreateRemoteServer {
                            address_editor,
                            address_error: None,
                            ssh_prompt: None,
                            _creating: None,
                        });
                        cx.notify()
                    })
                    .log_err(),
            };
            None
        });

        editor.update(cx, |this, _| {
            this.set_read_only(true);
        });
        self.mode = Mode::CreateRemoteServer(CreateRemoteServer {
            address_editor: editor,
            address_error: None,
            ssh_prompt: Some(ssh_prompt),
            _creating: Some(creating),
        });
    }

    #[cfg(target_os = "windows")]
    fn connect_wsl_distro(
        &mut self,
        picker: Entity<Picker<crate::wsl_picker::WslPickerDelegate>>,
        distro: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let connection_options = WslConnectionOptions {
            distro_name: distro,
            user: None,
        };

        let prompt = cx.new(|cx| {
            RemoteConnectionPrompt::new(
                connection_options.distro_name.clone(),
                None,
                true,
                false,
                window,
                cx,
            )
        });
        // The dialog shows it on its project, where it holds the keys while
        // the host asks (see `RemoteConnectionPrompt::holds_the_keys`).
        prompt.update(cx, |prompt, _| prompt.show_on(self.workspace.clone()));
        let connection = connect(
            ConnectionIdentifier::setup(),
            connection_options.clone().into(),
            prompt.clone(),
            window,
            cx,
        )
        .prompt_err("Failed to connect", window, cx, |_, _, _| None);

        let wsl_picker = picker.clone();
        let creating = cx.spawn_in(window, async move |this, cx| {
            match connection.await {
                Some(Some(client)) => this.update_in(cx, |this, window, cx| {
                    telemetry::event!("WSL Distro Added");
                    this.retained_connections.push(client);
                    let Some(fs) = this
                        .workspace
                        .read_with(cx, |workspace, cx| {
                            workspace.project().read(cx).fs().clone()
                        })
                        .log_err()
                    else {
                        return;
                    };

                    crate::add_wsl_distro(fs, &connection_options, cx);
                    this.mode = Mode::default_mode(&BTreeSet::new(), cx);
                    this.focus_handle(cx).focus(window, cx);
                    cx.notify();
                }),
                _ => this.update(cx, |this, cx| {
                    this.mode = Mode::AddWslDistro(AddWslDistro {
                        picker: wsl_picker,
                        connection_prompt: None,
                        _creating: None,
                    });
                    cx.notify();
                }),
            }
            .log_err();
        });

        self.mode = Mode::AddWslDistro(AddWslDistro {
            picker,
            connection_prompt: Some(prompt),
            _creating: Some(creating),
        });
    }

    fn view_server_options(
        &mut self,
        (server_index, connection): (ServerIndex, RemoteConnectionOptions),
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.mode = Mode::ViewServerOptions(match (server_index, connection) {
            (ServerIndex::Ssh(server_index), RemoteConnectionOptions::Ssh(connection)) => {
                ViewServerOptionsState::Ssh {
                    connection,
                    server_index,
                    entries: std::array::from_fn(|_| NavigableEntry::focusable(cx)),
                }
            }
            (ServerIndex::Wsl(server_index), RemoteConnectionOptions::Wsl(connection)) => {
                ViewServerOptionsState::Wsl {
                    connection,
                    server_index,
                    entries: std::array::from_fn(|_| NavigableEntry::focusable(cx)),
                }
            }
            _ => {
                log::error!("server index and connection options mismatch");
                self.mode = Mode::default_mode(&BTreeSet::default(), cx);
                return;
            }
        });
        self.focus_handle(cx).focus(window, cx);
        cx.notify();
    }

    fn view_in_progress_dev_container(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.allow_dismissal = false;
        self.mode = Mode::CreateRemoteDevContainer(CreateRemoteDevContainer::new(
            DevContainerCreationProgress::Creating,
            cx,
        ));
        self.focus_handle(cx).focus(window, cx);
        cx.notify();
    }

    fn create_remote_project(
        &mut self,
        index: ServerIndex,
        connection_options: RemoteConnectionOptions,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };

        let create_new_window = self.create_new_window;
        workspace.update(cx, |_, cx| {
            cx.defer_in(window, move |workspace, window, cx| {
                let app_state = workspace.app_state().clone();
                workspace.toggle_modal(window, cx, |window, cx| {
                    RemoteConnectionModal::new(&connection_options, Vec::new(), window, cx)
                });
                // can be None if another copy of this modal opened in the meantime
                let Some(modal) = workspace.active_modal::<RemoteConnectionModal>(cx) else {
                    return;
                };
                let prompt = modal.read(cx).prompt.clone();
                let shows_on = cx.weak_entity();
                prompt.update(cx, |prompt, _| prompt.show_on(shows_on));

                let connect = connect(
                    ConnectionIdentifier::setup(),
                    connection_options.clone(),
                    prompt,
                    window,
                    cx,
                )
                .prompt_err("Failed to connect", window, cx, |_, _, _| None);

                cx.spawn_in(window, async move |workspace, cx| {
                    let session = connect.await;

                    workspace.update(cx, |workspace, cx| {
                        if let Some(prompt) = workspace.active_modal::<RemoteConnectionModal>(cx) {
                            prompt.update(cx, |prompt, cx| prompt.finished(cx))
                        }
                    })?;

                    let Some(Some(session)) = session else {
                        return workspace.update_in(cx, |workspace, window, cx| {
                            let weak = cx.entity().downgrade();
                            let fs = workspace.project().read(cx).fs().clone();
                            workspace.toggle_modal(window, cx, |window, cx| {
                                RemoteServerProjects::new(create_new_window, fs, window, weak, cx)
                            });
                        });
                    };

                    let (path_style, project) = cx.update(|_, cx| {
                        (
                            session.read(cx).path_style(),
                            project::Project::remote(
                                session,
                                app_state.client.clone(),
                                app_state.node_runtime.clone(),
                                app_state.user_store.clone(),
                                app_state.languages.clone(),
                                app_state.fs.clone(),
                                true,
                                cx,
                            ),
                        )
                    })?;

                    let home_dir = project
                        .read_with(cx, |project, cx| project.resolve_abs_path("~", cx))
                        .await
                        .and_then(|path| path.into_abs_path())
                        .map(|path| RemotePathBuf::new(path, path_style))
                        .unwrap_or_else(|| match path_style {
                            PathStyle::Unix => RemotePathBuf::from_str("/", PathStyle::Unix),
                            PathStyle::Windows => {
                                RemotePathBuf::from_str("C:\\", PathStyle::Windows)
                            }
                        });

                    workspace
                        .update_in(cx, |workspace, window, cx| {
                            let weak = cx.entity().downgrade();
                            workspace.toggle_modal(window, cx, |window, cx| {
                                RemoteServerProjects::project_picker(
                                    create_new_window,
                                    index,
                                    connection_options,
                                    project,
                                    home_dir,
                                    window,
                                    cx,
                                    weak,
                                )
                            });
                        })
                        .ok();
                    Ok(())
                })
                .detach();
            })
        })
    }

    fn confirm(&mut self, _: &menu::Confirm, window: &mut Window, cx: &mut Context<Self>) {
        match &self.mode {
            Mode::Default => self.confirm_default(false, window, cx),
            Mode::ViewServerOptions(_) => {}
            Mode::ProjectPicker(_) => {}
            Mode::CreateRemoteServer(state) => {
                if let Some(prompt) = state.ssh_prompt.as_ref() {
                    prompt.update(cx, |prompt, cx| {
                        prompt.confirm(window, cx);
                    });
                    return;
                }

                self.create_ssh_server(state.address_editor.clone(), window, cx);
            }
            Mode::CreateRemoteDevContainer(_) => {}
            Mode::EditNickname(state) => {
                let text = Some(state.editor.read(cx).text(cx)).filter(|text| !text.is_empty());
                let index = state.index;
                self.update_settings_file(cx, move |setting, _| {
                    if let Some(connections) = setting.ssh_connections.as_mut()
                        && let Some(connection) = connections.get_mut(index.0)
                    {
                        connection.nickname = text;
                    }
                });
                self.mode = Mode::default_mode(&self.ssh_config_servers, cx);
                self.focus_handle.focus(window, cx);
            }
            #[cfg(target_os = "windows")]
            Mode::AddWslDistro(state) => {
                let delegate = &state.picker.read(cx).delegate;
                let distro = delegate.selected_distro().unwrap();
                self.connect_wsl_distro(state.picker.clone(), distro, window, cx);
            }
        }
    }

    fn cancel(&mut self, _: &menu::Cancel, window: &mut Window, cx: &mut Context<Self>) {
        match &self.mode {
            Mode::Default => {
                if self.new_folder.take().is_some() {
                    self.focus_handle(cx).focus(window, cx);
                    cx.notify();
                } else if self.cancel_prompted_connection(cx) {
                    self.focus_handle(cx).focus(window, cx);
                    cx.notify();
                } else if !self.query_editor.read(cx).text(cx).is_empty() {
                    self.query_editor
                        .update(cx, |editor, cx| editor.clear(window, cx));
                } else {
                    cx.emit(DismissEvent);
                }
            }
            Mode::CreateRemoteServer(state) if state.ssh_prompt.is_some() => {
                let new_state = CreateRemoteServer::new(window, cx);
                let old_prompt = state.address_editor.read(cx).text(cx);
                new_state.address_editor.update(cx, |this, cx| {
                    this.set_text(old_prompt, window, cx);
                });

                self.mode = Mode::CreateRemoteServer(new_state);
                cx.notify();
            }
            Mode::CreateRemoteDevContainer(CreateRemoteDevContainer {
                progress: DevContainerCreationProgress::Error(_),
                ..
            }) => {
                cx.emit(DismissEvent);
            }
            _ => {
                self.allow_dismissal = true;
                self.mode = Mode::default_mode(&self.ssh_config_servers, cx);
                self.focus_handle(cx).focus(window, cx);
                cx.notify();
            }
        }
    }

    fn workspace_flags(workspace: &WeakEntity<Workspace>, cx: &App) -> (bool, bool) {
        let has_open_project = workspace
            .upgrade()
            .map(|workspace| {
                workspace
                    .read(cx)
                    .project()
                    .read(cx)
                    .visible_worktrees(cx)
                    .next()
                    .is_some()
            })
            .unwrap_or(false);
        let is_local = workspace
            .upgrade()
            .map(|workspace| workspace.read(cx).project().read(cx).is_local())
            .unwrap_or(true);
        (has_open_project, is_local)
    }

    /// Rebuilds the server list from the latest settings and ssh config while
    /// keeping the selected server, then lists its folder if that is missing.
    fn refresh_servers(&mut self, cx: &mut Context<Self>) {
        let previous_key = self.selected_server_key();
        self.state = DefaultState::new(&self.ssh_config_servers, cx);
        self.state.filter_sync(&self.query(cx));
        if let Some(key) = self.pending_select_key.clone()
            && let Some(ix) = self
                .state
                .servers
                .iter()
                .position(|server| server_key(server) == key)
        {
            self.pending_select_key = None;
            self.selected_server = ix;
            self.selected_row = 0;
        } else if let Some(key) = previous_key
            && let Some(ix) = self
                .state
                .servers
                .iter()
                .position(|server| server_key(server) == key)
        {
            self.selected_server = ix;
        }
        self.selected_server = self
            .selected_server
            .min(self.state.servers.len().saturating_sub(1));
        self.ensure_listing(cx);
        self.ensure_row_selection(cx);
        cx.notify();
    }

    /// Opens a saved remote project, mirroring whether a new window should be
    /// created based on the modal's `create_new_window` preference and whether
    /// the confirm was a secondary (platform-modifier) confirm.
    fn open_remote_project_entry(
        &mut self,
        _index: ServerIndex,
        project: RemoteProject,
        connection: Connection,
        secondary_confirm: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(app_state) = self
            .workspace
            .read_with(cx, |workspace, _| workspace.app_state().clone())
            .log_err()
        else {
            return;
        };
        let create_new_window = self.create_new_window;
        cx.emit(DismissEvent);

        let replace_window = match (create_new_window, secondary_confirm) {
            (true, false) | (false, true) => None,
            (true, true) | (false, false) => window.window_handle().downcast::<MultiWorkspace>(),
        };

        cx.spawn_in(window, async move |_, cx| {
            let result = open_remote_project(
                connection.into(),
                project.paths.into_iter().map(PathBuf::from).collect(),
                app_state,
                OpenOptions {
                    requesting_window: replace_window,
                    ..OpenOptions::default()
                },
                cx,
            )
            .await;
            if let Err(e) = result {
                log::error!("Failed to connect: {e:#}");
                cx.prompt(
                    gpui::PromptLevel::Critical,
                    "Failed to connect",
                    Some(&e.to_string()),
                    &["OK"],
                )
                .await
                .ok();
            }
        })
        .detach();
    }

    fn update_settings_file(
        &mut self,
        cx: &mut Context<Self>,
        f: impl FnOnce(&mut RemoteSettingsContent, &App) + Send + Sync + 'static,
    ) {
        let Some(fs) = self
            .workspace
            .read_with(cx, |workspace, _| workspace.app_state().fs.clone())
            .log_err()
        else {
            return;
        };
        update_settings_file(fs, cx, move |setting, cx| f(&mut setting.remote, cx));
    }

    fn delete_ssh_server(&mut self, server: SshServerIndex, cx: &mut Context<Self>) {
        self.update_settings_file(cx, move |setting, _| {
            if let Some(connections) = setting.ssh_connections.as_mut()
                && connections.get(server.0).is_some()
            {
                connections.remove(server.0);
            }
        });
    }

    fn delete_remote_project(
        &mut self,
        server: ServerIndex,
        project: &RemoteProject,
        cx: &mut Context<Self>,
    ) {
        match server {
            ServerIndex::Ssh(server) => {
                self.delete_ssh_project(server, project, cx);
            }
            ServerIndex::Wsl(server) => {
                self.delete_wsl_project(server, project, cx);
            }
        }
    }

    fn delete_ssh_project(
        &mut self,
        server: SshServerIndex,
        project: &RemoteProject,
        cx: &mut Context<Self>,
    ) {
        let project = project.clone();
        self.update_settings_file(cx, move |setting, _| {
            if let Some(server) = setting
                .ssh_connections
                .as_mut()
                .and_then(|connections| connections.get_mut(server.0))
            {
                server.projects.remove(&project);
            }
        });
    }

    fn delete_wsl_project(
        &mut self,
        server: WslServerIndex,
        project: &RemoteProject,
        cx: &mut Context<Self>,
    ) {
        let project = project.clone();
        self.update_settings_file(cx, move |setting, _| {
            if let Some(server) = setting
                .wsl_connections
                .as_mut()
                .and_then(|connections| connections.get_mut(server.0))
            {
                server.projects.remove(&project);
            }
        });
    }

    fn delete_wsl_distro(&mut self, server: WslServerIndex, cx: &mut Context<Self>) {
        self.update_settings_file(cx, move |setting, _| {
            if let Some(connections) = setting.wsl_connections.as_mut() {
                connections.remove(server.0);
            }
        });
    }

    fn add_ssh_server(
        &mut self,
        connection_options: remote::SshConnectionOptions,
        cx: &mut Context<Self>,
    ) {
        self.pending_select_key = Some(connection_options.connection_string());
        self.update_settings_file(cx, move |setting, _| {
            setting
                .ssh_connections
                .get_or_insert(Default::default())
                .push(SshConnection {
                    host: connection_options.host.to_string(),
                    username: connection_options.username,
                    port: connection_options.port,
                    projects: BTreeSet::new(),
                    nickname: None,
                    projects_root: None,
                    args: connection_options.args.unwrap_or_default(),
                    upload_binary_over_ssh: None,
                    port_forwards: connection_options.port_forwards,
                    connection_timeout: connection_options.connection_timeout,
                })
        });
    }

    fn edit_in_dev_container_json(
        &mut self,
        config: Option<DevContainerConfig>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(workspace) = self.workspace.upgrade() else {
            cx.emit(DismissEvent);
            cx.notify();
            return;
        };

        let config_path = config
            .map(|c| c.config_path)
            .unwrap_or_else(|| PathBuf::from(".devcontainer/devcontainer.json"));

        workspace.update(cx, |workspace, cx| {
            let project = workspace.project().clone();

            let worktree = project
                .read(cx)
                .visible_worktrees(cx)
                .find_map(|tree| tree.read(cx).root_entry()?.is_dir().then_some(tree));

            if let Some(worktree) = worktree {
                let tree_id = worktree.read(cx).id();
                let devcontainer_path =
                    match RelPath::new(&config_path, util::paths::PathStyle::Unix) {
                        Ok(path) => path.into_owned(),
                        Err(error) => {
                            log::error!(
                                "Invalid devcontainer path: {} - {}",
                                config_path.display(),
                                error
                            );
                            return;
                        }
                    };
                cx.spawn_in(window, async move |workspace, cx| {
                    workspace
                        .update_in(cx, |workspace, window, cx| {
                            workspace.open_path(
                                (tree_id, devcontainer_path),
                                None,
                                true,
                                window,
                                cx,
                            )
                        })?
                        .await
                })
                .detach();
            } else {
                return;
            }
        });
        cx.emit(DismissEvent);
        cx.notify();
    }

    fn init_dev_container_mode(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let configs = self
            .workspace
            .read_with(cx, |workspace, cx| find_devcontainer_configs(workspace, cx))
            .unwrap_or_default();

        if configs.len() > 1 {
            let delegate = DevContainerPickerDelegate::new(configs, cx.weak_entity());
            self.dev_container_picker =
                Some(cx.new(|cx| Picker::uniform_list(delegate, window, cx).embedded()));

            let state =
                CreateRemoteDevContainer::new(DevContainerCreationProgress::SelectingConfig, cx);
            self.mode = Mode::CreateRemoteDevContainer(state);
            cx.notify();
        } else if let Some((app_state, context)) = self
            .workspace
            .read_with(cx, |workspace, cx| {
                let app_state = workspace.app_state().clone();
                let context = DevContainerContext::from_workspace(workspace, cx)?;
                Some((app_state, context))
            })
            .ok()
            .flatten()
        {
            let config = configs.into_iter().next();
            self.open_dev_container(config, app_state, context, window, cx);
            self.view_in_progress_dev_container(window, cx);
        } else {
            log::error!("No active project directory for Dev Container");
        }
    }

    fn open_dev_container(
        &self,
        config: Option<DevContainerConfig>,
        app_state: Arc<AppState>,
        context: DevContainerContext,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let replace_window = window.window_handle().downcast::<MultiWorkspace>();
        let app_state = Arc::downgrade(&app_state);

        cx.spawn_in(window, async move |entity, cx| {
            let environment = context.environment(cx).await;

            let (dev_container_connection, starting_dir) =
                match start_dev_container_with_config(context, config, environment).await {
                    Ok((c, s)) => (c, s),
                    Err(e) => {
                        log::error!("Failed to start dev container: {:?}", e);
                        cx.prompt(
                            gpui::PromptLevel::Critical,
                            "Failed to start Dev Container. See logs for details",
                            Some(&format!("{e}")),
                            &["OK"],
                        )
                        .await
                        .ok();
                        entity
                            .update_in(cx, |remote_server_projects, window, cx| {
                                remote_server_projects.allow_dismissal = true;
                                remote_server_projects.mode =
                                    Mode::CreateRemoteDevContainer(CreateRemoteDevContainer::new(
                                        DevContainerCreationProgress::Error(format!("{e}")),
                                        cx,
                                    ));
                                remote_server_projects.focus_handle(cx).focus(window, cx);
                            })
                            .ok();
                        return;
                    }
                };
            cx.update(|_, cx| {
                ExtensionStore::global(cx).update(cx, |this, cx| {
                    for extension in &dev_container_connection.extension_ids {
                        log::info!("Installing extension {extension} from devcontainer");
                        this.install_latest_extension(Arc::from(extension.clone()), cx);
                    }
                })
            })
            .log_err();

            entity
                .update(cx, |this, cx| {
                    this.allow_dismissal = true;
                    cx.emit(DismissEvent);
                })
                .log_err();

            let Some(app_state) = app_state.upgrade() else {
                return;
            };
            let result = open_remote_project(
                Connection::DevContainer(dev_container_connection).into(),
                vec![starting_dir].into_iter().map(PathBuf::from).collect(),
                app_state,
                OpenOptions {
                    requesting_window: replace_window,
                    ..OpenOptions::default()
                },
                cx,
            )
            .await;
            if let Err(e) = result {
                log::error!("Failed to connect: {e:#}");
                cx.prompt(
                    gpui::PromptLevel::Critical,
                    "Failed to connect",
                    Some(&e.to_string()),
                    &["OK"],
                )
                .await
                .ok();
            }
        })
        .detach();
    }

    fn render_create_dev_container(
        &self,
        state: &CreateRemoteDevContainer,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        match &state.progress {
            DevContainerCreationProgress::Error(message) => {
                let view = Navigable::new(
                    div()
                        .child(
                            div().track_focus(&self.focus_handle(cx)).size_full().child(
                                v_flex().py_1().child(
                                    ListItem::new("Error")
                                        .inset(true)
                                        .selectable(false)
                                        .spacing(ui::ListItemSpacing::Sparse)
                                        .start_slot(
                                            Icon::new(IconName::XCircle).color(Color::Error),
                                        )
                                        .child(Label::new("Error Creating Dev Container:"))
                                        .child(Label::new(message).buffer_font(cx)),
                                ),
                            ),
                        )
                        .child(ListSeparator)
                        .child(
                            div()
                                .id("devcontainer-see-log")
                                .track_focus(&state.view_logs_entry.focus_handle)
                                .on_action(cx.listener(|_, _: &menu::Confirm, window, cx| {
                                    window.dispatch_action(Box::new(OpenLog), cx);
                                    cx.emit(DismissEvent);
                                    cx.notify();
                                }))
                                .child(
                                    ListItem::new("li-devcontainer-see-log")
                                        .toggle_state(
                                            state
                                                .view_logs_entry
                                                .focus_handle
                                                .contains_focused(window, cx),
                                        )
                                        .inset(true)
                                        .spacing(ui::ListItemSpacing::Sparse)
                                        .start_slot(
                                            Icon::new(IconName::File)
                                                .color(Color::Muted)
                                                .size(IconSize::Small),
                                        )
                                        .child(Label::new("Open Zed Log"))
                                        .on_click(cx.listener(|_, _, window, cx| {
                                            window.dispatch_action(Box::new(OpenLog), cx);
                                            cx.emit(DismissEvent);
                                            cx.notify();
                                        })),
                                ),
                        )
                        .child(
                            div()
                                .id("devcontainer-go-back")
                                .track_focus(&state.back_entry.focus_handle)
                                .on_action(cx.listener(|this, _: &menu::Confirm, window, cx| {
                                    this.cancel(&menu::Cancel, window, cx);
                                    cx.notify();
                                }))
                                .child(
                                    ListItem::new("li-devcontainer-go-back")
                                        .toggle_state(
                                            state
                                                .back_entry
                                                .focus_handle
                                                .contains_focused(window, cx),
                                        )
                                        .inset(true)
                                        .spacing(ui::ListItemSpacing::Sparse)
                                        .start_slot(
                                            Icon::new(IconName::Exit)
                                                .color(Color::Muted)
                                                .size(IconSize::Small),
                                        )
                                        .child(Label::new("Exit"))
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.cancel(&menu::Cancel, window, cx);
                                            cx.notify();
                                        })),
                                ),
                        )
                        .into_any_element(),
                )
                .entry(state.view_logs_entry.clone())
                .entry(state.back_entry.clone());
                view.render(window, cx).into_any_element()
            }
            DevContainerCreationProgress::SelectingConfig => {
                self.render_config_selection(window, cx).into_any_element()
            }
            DevContainerCreationProgress::Creating => {
                self.focus_handle(cx).focus(window, cx);
                div()
                    .track_focus(&self.focus_handle(cx))
                    .size_full()
                    .child(
                        v_flex()
                            .pb_1()
                            .child(
                                ModalHeader::new().child(
                                    Headline::new("Dev Containers").size(HeadlineSize::XSmall),
                                ),
                            )
                            .child(ListSeparator)
                            .child(
                                ListItem::new("creating")
                                    .inset(true)
                                    .spacing(ui::ListItemSpacing::Sparse)
                                    .disabled(true)
                                    .start_slot(
                                        Icon::new(IconName::ArrowCircle)
                                            .color(Color::Muted)
                                            .with_rotate_animation(2),
                                    )
                                    .child(
                                        h_flex()
                                            .opacity(0.6)
                                            .gap_1()
                                            .child(Label::new("Creating Dev Container"))
                                            .child(LoadingLabel::new("")),
                                    ),
                            ),
                    )
                    .into_any_element()
            }
        }
    }

    fn render_config_selection(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let Some(picker) = &self.dev_container_picker else {
            return div().into_any_element();
        };

        let content = v_flex().pb_1().child(picker.clone().into_any_element());

        picker.focus_handle(cx).focus(window, cx);

        content.into_any_element()
    }

    fn render_create_remote_server(
        &self,
        state: &CreateRemoteServer,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let ssh_prompt = state.ssh_prompt.clone();

        state.address_editor.update(cx, |editor, cx| {
            if editor.text(cx).is_empty() {
                editor.set_placeholder_text("ssh user@example -p 2222", window, cx);
            }
        });

        let theme = cx.theme();

        v_flex()
            .track_focus(&self.focus_handle(cx))
            .id("create-remote-server")
            .overflow_hidden()
            .size_full()
            .flex_1()
            .child(
                div()
                    .p_2()
                    .border_b_1()
                    .border_color(theme.colors().border_variant)
                    .child(state.address_editor.clone()),
            )
            .child(
                h_flex()
                    .bg(theme.colors().editor_background)
                    .rounded_b_sm()
                    .w_full()
                    .map(|this| {
                        if let Some(ssh_prompt) = ssh_prompt {
                            this.child(h_flex().w_full().child(ssh_prompt))
                        } else if let Some(address_error) = &state.address_error {
                            this.child(
                                h_flex().p_2().w_full().gap_2().child(
                                    Label::new(address_error.clone())
                                        .size(LabelSize::Small)
                                        .color(Color::Error),
                                ),
                            )
                        } else {
                            this.child(
                                h_flex()
                                    .p_2()
                                    .w_full()
                                    .gap_1()
                                    .child(
                                        Label::new(
                                            "Enter the command you use to SSH into this server.",
                                        )
                                        .color(Color::Muted)
                                        .size(LabelSize::Small),
                                    )
                                    .child(
                                        Button::new("learn-more", "Learn More")
                                            .label_size(LabelSize::Small)
                                            .end_icon(
                                                Icon::new(IconName::ArrowUpRight)
                                                    .size(IconSize::XSmall),
                                            )
                                            .on_click(|_, _, cx| {
                                                cx.open_url(
                                                    "https://zed.dev/docs/remote-development",
                                                );
                                            }),
                                    ),
                            )
                        }
                    }),
            )
    }

    #[cfg(target_os = "windows")]
    fn render_add_wsl_distro(
        &self,
        state: &AddWslDistro,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let connection_prompt = state.connection_prompt.clone();

        state.picker.update(cx, |picker, cx| {
            picker.focus_handle(cx).focus(window, cx);
        });

        v_flex()
            .id("add-wsl-distro")
            .overflow_hidden()
            .size_full()
            .flex_1()
            .map(|this| {
                if let Some(connection_prompt) = connection_prompt {
                    this.child(connection_prompt)
                } else {
                    this.child(state.picker.clone())
                }
            })
    }

    fn render_view_options(
        &mut self,
        options: ViewServerOptionsState,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let last_entry = options.entries().last().unwrap();

        let mut view = Navigable::new(
            div()
                .track_focus(&self.focus_handle(cx))
                .size_full()
                .child(match &options {
                    ViewServerOptionsState::Ssh { connection, .. } => SshConnectionHeader {
                        connection_string: connection.host.to_string().into(),
                        paths: Default::default(),
                        nickname: connection.nickname.clone().map(|s| s.into()),
                        is_wsl: false,
                        is_devcontainer: false,
                    }
                    .render(window, cx)
                    .into_any_element(),
                    ViewServerOptionsState::Wsl { connection, .. } => SshConnectionHeader {
                        connection_string: connection.distro_name.clone().into(),
                        paths: Default::default(),
                        nickname: None,
                        is_wsl: true,
                        is_devcontainer: false,
                    }
                    .render(window, cx)
                    .into_any_element(),
                })
                .child(
                    v_flex()
                        .pb_1()
                        .child(ListSeparator)
                        .map(|this| match &options {
                            ViewServerOptionsState::Ssh {
                                connection,
                                entries,
                                server_index,
                            } => this.child(self.render_edit_ssh(
                                connection,
                                *server_index,
                                entries,
                                window,
                                cx,
                            )),
                            ViewServerOptionsState::Wsl {
                                connection,
                                entries,
                                server_index,
                            } => this.child(self.render_edit_wsl(
                                connection,
                                *server_index,
                                entries,
                                window,
                                cx,
                            )),
                        })
                        .child(ListSeparator)
                        .child({
                            div()
                                .id("ssh-options-copy-server-address")
                                .track_focus(&last_entry.focus_handle)
                                .on_action(cx.listener(|this, _: &menu::Confirm, window, cx| {
                                    this.mode = Mode::default_mode(&this.ssh_config_servers, cx);
                                    cx.focus_self(window);
                                    cx.notify();
                                }))
                                .child(
                                    ListItem::new("go-back")
                                        .toggle_state(
                                            last_entry.focus_handle.contains_focused(window, cx),
                                        )
                                        .inset(true)
                                        .spacing(ui::ListItemSpacing::Sparse)
                                        .start_slot(
                                            Icon::new(IconName::ArrowLeft).color(Color::Muted),
                                        )
                                        .child(Label::new("Go Back"))
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.mode =
                                                Mode::default_mode(&this.ssh_config_servers, cx);
                                            cx.focus_self(window);
                                            cx.notify()
                                        })),
                                )
                        }),
                )
                .into_any_element(),
        );

        for entry in options.entries() {
            view = view.entry(entry.clone());
        }

        view.render(window, cx).into_any_element()
    }

    fn render_edit_wsl(
        &self,
        connection: &WslConnectionOptions,
        index: WslServerIndex,
        entries: &[NavigableEntry],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let distro_name = SharedString::new(connection.distro_name.clone());

        v_flex().child({
            fn remove_wsl_distro(
                remote_servers: Entity<RemoteServerProjects>,
                index: WslServerIndex,
                distro_name: SharedString,
                window: &mut Window,
                cx: &mut App,
            ) {
                let prompt_message = format!("Remove WSL distro `{}`?", distro_name);

                let confirmation = window.prompt(
                    PromptLevel::Warning,
                    &prompt_message,
                    None,
                    &["Yes, remove it", "No, keep it"],
                    cx,
                );

                cx.spawn(async move |cx| {
                    if confirmation.await.ok() == Some(0) {
                        remote_servers.update(cx, |this, cx| {
                            this.delete_wsl_distro(index, cx);
                        });
                        remote_servers.update(cx, |this, cx| {
                            this.mode = Mode::default_mode(&this.ssh_config_servers, cx);
                            cx.notify();
                        });
                    }
                    anyhow::Ok(())
                })
                .detach_and_log_err(cx);
            }
            div()
                .id("wsl-options-remove-distro")
                .track_focus(&entries[0].focus_handle)
                .on_action(cx.listener({
                    let distro_name = distro_name.clone();
                    move |_, _: &menu::Confirm, window, cx| {
                        remove_wsl_distro(cx.entity(), index, distro_name.clone(), window, cx);
                    }
                }))
                .child(
                    ListItem::new("remove-distro")
                        .toggle_state(entries[0].focus_handle.contains_focused(window, cx))
                        .inset(true)
                        .spacing(ui::ListItemSpacing::Sparse)
                        .start_slot(Icon::new(IconName::Trash).color(Color::Error))
                        .child(Label::new("Remove Distro").color(Color::Error))
                        .on_click(cx.listener(move |_, _, window, cx| {
                            remove_wsl_distro(cx.entity(), index, distro_name.clone(), window, cx);
                        })),
                )
        })
    }

    fn render_edit_ssh(
        &self,
        connection: &SshConnectionOptions,
        index: SshServerIndex,
        entries: &[NavigableEntry],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let connection_string = SharedString::new(connection.host.to_string());

        v_flex()
            .child({
                let label = if connection.nickname.is_some() {
                    "Edit Nickname"
                } else {
                    "Add Nickname to Server"
                };
                div()
                    .id("ssh-options-add-nickname")
                    .track_focus(&entries[0].focus_handle)
                    .on_action(cx.listener(move |this, _: &menu::Confirm, window, cx| {
                        this.mode = Mode::EditNickname(EditNicknameState::new(index, window, cx));
                        cx.notify();
                    }))
                    .child(
                        ListItem::new("add-nickname")
                            .toggle_state(entries[0].focus_handle.contains_focused(window, cx))
                            .inset(true)
                            .spacing(ui::ListItemSpacing::Sparse)
                            .start_slot(Icon::new(IconName::Pencil).color(Color::Muted))
                            .child(Label::new(label))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.mode =
                                    Mode::EditNickname(EditNicknameState::new(index, window, cx));
                                cx.notify();
                            })),
                    )
            })
            .child({
                let workspace = self.workspace.clone();
                fn callback(
                    workspace: WeakEntity<Workspace>,
                    connection_string: SharedString,
                    cx: &mut App,
                ) {
                    cx.write_to_clipboard(ClipboardItem::new_string(connection_string.to_string()));
                    workspace
                        .update(cx, |this, cx| {
                            struct SshServerAddressCopiedToClipboard;
                            let notification = format!(
                                "Copied server address ({}) to clipboard",
                                connection_string
                            );

                            this.show_toast(
                                Toast::new(
                                    NotificationId::composite::<SshServerAddressCopiedToClipboard>(
                                        connection_string.clone(),
                                    ),
                                    notification,
                                )
                                .autohide(),
                                cx,
                            );
                        })
                        .ok();
                }
                div()
                    .id("ssh-options-copy-server-address")
                    .track_focus(&entries[1].focus_handle)
                    .on_action({
                        let connection_string = connection_string.clone();
                        let workspace = self.workspace.clone();
                        move |_: &menu::Confirm, _, cx| {
                            callback(workspace.clone(), connection_string.clone(), cx);
                        }
                    })
                    .child(
                        ListItem::new("copy-server-address")
                            .toggle_state(entries[1].focus_handle.contains_focused(window, cx))
                            .inset(true)
                            .spacing(ui::ListItemSpacing::Sparse)
                            .start_slot(Icon::new(IconName::Copy).color(Color::Muted))
                            .child(Label::new("Copy Server Address"))
                            .end_slot(Label::new(connection_string.clone()).color(Color::Muted))
                            .show_end_slot_on_hover()
                            .on_click({
                                let connection_string = connection_string.clone();
                                move |_, _, cx| {
                                    callback(workspace.clone(), connection_string.clone(), cx);
                                }
                            }),
                    )
            })
            .child({
                fn remove_ssh_server(
                    remote_servers: Entity<RemoteServerProjects>,
                    index: SshServerIndex,
                    connection_string: SharedString,
                    window: &mut Window,
                    cx: &mut App,
                ) {
                    let prompt_message = format!("Remove server `{}`?", connection_string);

                    let confirmation = window.prompt(
                        PromptLevel::Warning,
                        &prompt_message,
                        None,
                        &["Yes, remove it", "No, keep it"],
                        cx,
                    );

                    cx.spawn(async move |cx| {
                        if confirmation.await.ok() == Some(0) {
                            remote_servers.update(cx, |this, cx| {
                                this.delete_ssh_server(index, cx);
                            });
                            remote_servers.update(cx, |this, cx| {
                                this.mode = Mode::default_mode(&this.ssh_config_servers, cx);
                                cx.notify();
                            });
                        }
                        anyhow::Ok(())
                    })
                    .detach_and_log_err(cx);
                }
                div()
                    .id("ssh-options-copy-server-address")
                    .track_focus(&entries[2].focus_handle)
                    .on_action(cx.listener({
                        let connection_string = connection_string.clone();
                        move |_, _: &menu::Confirm, window, cx| {
                            remove_ssh_server(
                                cx.entity(),
                                index,
                                connection_string.clone(),
                                window,
                                cx,
                            );
                        }
                    }))
                    .child(
                        ListItem::new("remove-server")
                            .toggle_state(entries[2].focus_handle.contains_focused(window, cx))
                            .inset(true)
                            .spacing(ui::ListItemSpacing::Sparse)
                            .start_slot(Icon::new(IconName::Trash).color(Color::Error))
                            .child(Label::new("Remove Server").color(Color::Error))
                            .on_click(cx.listener(move |_, _, window, cx| {
                                remove_ssh_server(
                                    cx.entity(),
                                    index,
                                    connection_string.clone(),
                                    window,
                                    cx,
                                );
                            })),
                    )
            })
    }

    fn render_edit_nickname(
        &self,
        state: &EditNicknameState,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let Some(connection) = RemoteSettings::get_global(cx)
            .ssh_connections()
            .nth(state.index.0)
        else {
            return v_flex()
                .id("ssh-edit-nickname")
                .track_focus(&self.focus_handle(cx));
        };

        let connection_string = connection.host.clone();
        let nickname = connection.nickname.map(|s| s.into());

        v_flex()
            .id("ssh-edit-nickname")
            .track_focus(&self.focus_handle(cx))
            .child(
                SshConnectionHeader {
                    connection_string: connection_string.into(),
                    paths: Default::default(),
                    nickname,
                    is_wsl: false,
                    is_devcontainer: false,
                }
                .render(window, cx),
            )
            .child(
                h_flex()
                    .p_2()
                    .border_t_1()
                    .border_color(cx.theme().colors().border_variant)
                    .child(state.editor.clone()),
            )
    }

    fn create_host_from_ssh_config(
        &mut self,
        ssh_config_host: &SharedString,
        cx: &mut Context<'_, Self>,
    ) -> SshServerIndex {
        let new_ix = RemoteSettings::get_global(cx).ssh_connections().count();

        self.add_ssh_server(
            SshConnectionOptions {
                host: ssh_config_host.to_string().into(),
                ..SshConnectionOptions::default()
            },
            cx,
        );
        self.mode = Mode::default_mode(&self.ssh_config_servers, cx);
        SshServerIndex(new_ix)
    }
}

actions!(
    remote_servers,
    [
        /// Creates a folder in the directory shown in the remote projects window.
        NewFolder,
        /// Lists the directory shown in the remote projects window again.
        RefreshListing,
        /// Moves keyboard focus between the server list and the project list.
        TogglePane,
        /// Makes the folder shown in the remote projects window the one it
        /// starts in for this server.
        MakeDefaultFolder,
        /// Deletes the character before the cursor in the search box, or
        /// shows the parent folder when the box is empty.
        DeleteOrGoUp
    ]
);

#[derive(Copy, Clone, PartialEq, Eq)]
enum PaneFocus {
    Servers,
    Projects,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum OpenMarker {
    Closed,
    OpenHere,
    OpenElsewhere,
}

struct OpenProject {
    key: String,
    paths: Vec<String>,
    in_this_window: bool,
}

#[derive(Clone)]
struct EntryRow {
    server: usize,
    saved: Option<usize>,
    name: SharedString,
    detail: SharedString,
    paths: Vec<String>,
    last_opened: Option<DateTime<Utc>>,
    open_in: OpenMarker,
    can_enter: bool,
    /// The first row inside a folder, which opens that folder itself.
    this_folder: bool,
    highlights: Vec<usize>,
    server_label: Option<SharedString>,
}

enum Row {
    Section {
        title: SharedString,
        meta: Option<SharedString>,
    },
    Entry(EntryRow),
    ServerHit {
        server: usize,
        highlights: Vec<usize>,
    },
    Connect,
    Status(SharedString),
    Note(SharedString),
    Error(SharedString),
    Prompt(Entity<RemoteConnectionPrompt>),
    NewFolder(Entity<Editor>),
}

/// A query that starts like a path browses that folder: `dir` is listed and
/// `last`, the text after the final separator, filters it.
struct PathQuery {
    dir: String,
    last: String,
}

fn is_drive_path(text: &str) -> bool {
    let mut chars = text.chars();
    matches!(
        (chars.next(), chars.next(), chars.next()),
        (Some(drive), Some(':'), Some('/' | '\\')) if drive.is_ascii_alphabetic()
    )
}

impl Row {
    fn is_selectable(&self) -> bool {
        matches!(self, Row::Entry(_) | Row::Connect | Row::ServerHit { .. })
    }
}

fn server_key_for_options(options: &RemoteConnectionOptions) -> String {
    match options {
        RemoteConnectionOptions::Ssh(options) => options.connection_string(),
        RemoteConnectionOptions::Wsl(options) => format!("wsl:{}", options.distro_name),
        RemoteConnectionOptions::Docker(options) => format!("docker:{}", options.name),
        #[cfg(any(test, feature = "test-support"))]
        RemoteConnectionOptions::Mock(options) => format!("mock-{}", options.id),
    }
}

fn server_key(entry: &RemoteEntry) -> String {
    server_key_for_options(&entry.connection().into_owned().into())
}

fn ssh_options(entry: &RemoteEntry) -> Option<SshConnectionOptions> {
    match entry.connection().into_owned().into() {
        RemoteConnectionOptions::Ssh(options) => Some(options),
        _ => None,
    }
}

fn root_setting(entry: &RemoteEntry) -> Option<String> {
    match entry {
        RemoteEntry::Project {
            connection: Connection::Ssh(connection),
            ..
        } => connection.projects_root.clone(),
        _ => None,
    }
}

fn saved_projects(entry: &RemoteEntry) -> &[ProjectEntry] {
    match entry {
        RemoteEntry::Project { projects, .. } => projects,
        RemoteEntry::SshConfig { .. } => &[],
    }
}

impl RemoteServerProjects {
    fn query(&self, cx: &App) -> String {
        self.query_editor.read(cx).text(cx).trim().to_string()
    }

    fn selected_entry(&self) -> Option<&RemoteEntry> {
        self.state.servers.get(self.selected_server)
    }

    fn selected_server_key(&self) -> Option<String> {
        self.selected_entry().map(server_key)
    }

    fn home_dir(&self, key: &str) -> Option<String> {
        self.cache.server(key).and_then(|cache| cache.home.clone())
    }

    fn resolved_root(&self, entry: &RemoteEntry) -> Option<String> {
        let home = self.home_dir(&server_key(entry));
        browser::resolve_root(root_setting(entry).as_deref(), home.as_deref())
    }

    /// The directory the right pane lists: the folder the user entered, or the root.
    fn listing_dir(&self, entry: &RemoteEntry) -> Option<String> {
        self.browsers
            .get(&server_key(entry))
            .and_then(|browser| browser.current_dir.clone())
            .or_else(|| self.resolved_root(entry))
    }

    /// The typed query as a folder to browse, when it starts with `~`, `/`
    /// or a drive letter on an SSH server.
    fn path_query(&self, cx: &App) -> Option<PathQuery> {
        let entry = self.selected_entry()?;
        ssh_options(entry)?;
        let query = self.query(cx);
        let expanded = if let Some(rest) = query.strip_prefix('~') {
            let home = self.home_dir(&server_key(entry))?;
            if rest.is_empty() {
                return Some(PathQuery {
                    dir: home,
                    last: String::new(),
                });
            }
            // Windows homes use backslashes even when `~/` was typed.
            let sep = browser::separator(&home);
            format!("{home}{}", rest.replace(['/', '\\'], &sep.to_string()))
        } else if query.starts_with('/') || is_drive_path(&query) {
            query
        } else {
            return None;
        };
        let cut = expanded.rfind(['/', '\\'])?;
        let (dir, last) = expanded.split_at(cut);
        let mut last = last.chars();
        let sep = last.next()?;
        let dir = if dir.is_empty() || dir.ends_with(':') {
            // `/name` lists the filesystem root, `C:\name` the drive.
            format!("{dir}{sep}")
        } else {
            dir.to_string()
        };
        Some(PathQuery {
            dir: browser::normalize_path(&dir),
            last: last.as_str().to_string(),
        })
    }

    /// The folder the right pane shows: the typed path, the folder the user
    /// went to, or the root.
    fn shown_dir(&self, cx: &App) -> Option<String> {
        if let Some(path_query) = self.path_query(cx) {
            return Some(path_query.dir);
        }
        self.listing_dir(self.selected_entry()?)
    }

    fn caret_at_end_of_query(&self, cx: &mut App) -> bool {
        self.query_editor.update(cx, |editor, cx| {
            let snapshot = editor.display_snapshot(cx);
            let head = editor
                .selections
                .newest::<MultiBufferOffset>(&snapshot)
                .head();
            head == editor.buffer().read(cx).len(cx)
        })
    }

    fn last_opened(&self, key: &str, paths: &[String]) -> Option<DateTime<Utc>> {
        self.recent_times
            .get(&(key.to_string(), paths.to_vec()))
            .copied()
    }

    /// The current window is taken out of the app while it updates, so its
    /// root comes from `window`; other windows are read through their handles.
    fn refresh_open_projects(&mut self, window: &Window, cx: &App) {
        self.open_projects.clear();
        if let Some(Some(root)) = window.root::<MultiWorkspace>() {
            Self::collect_open_projects(
                &mut self.open_projects,
                root.read(cx),
                true,
                cx,
            );
        }
        for other in cx.windows() {
            let Some(other) = other.downcast::<MultiWorkspace>() else {
                continue;
            };
            let handle: AnyWindowHandle = other.into();
            if handle == self.window_handle {
                continue;
            }
            if let Ok(multi_workspace) = other.read(cx) {
                Self::collect_open_projects(&mut self.open_projects, multi_workspace, false, cx);
            }
        }
    }

    fn collect_open_projects(
        open_projects: &mut Vec<OpenProject>,
        multi_workspace: &MultiWorkspace,
        in_this_window: bool,
        cx: &App,
    ) {
        for workspace in multi_workspace.workspaces() {
            let workspace = workspace.read(cx);
            let Some(options) = workspace.project().read(cx).remote_connection_options(cx) else {
                continue;
            };
            let mut paths: Vec<String> = workspace
                .root_paths(cx)
                .iter()
                .map(|path| browser::normalize_path(&path.to_string_lossy()))
                .collect();
            paths.sort();
            open_projects.push(OpenProject {
                key: server_key_for_options(&options),
                paths,
                in_this_window,
            });
        }
    }

    fn open_marker(&self, key: &str, paths: &[String]) -> OpenMarker {
        let mut wanted = paths.to_vec();
        wanted.sort();
        match self
            .open_projects
            .iter()
            .find(|open| open.key == key && open.paths == wanted)
        {
            Some(open) if open.in_this_window => OpenMarker::OpenHere,
            Some(_) => OpenMarker::OpenElsewhere,
            None => OpenMarker::Closed,
        }
    }

    fn server_has_open_project(&self, key: &str) -> bool {
        self.open_projects.iter().any(|open| open.key == key)
    }

    fn rows(&self, cx: &App) -> Vec<Row> {
        let Some(entry) = self.selected_entry() else {
            return Vec::new();
        };
        if let Some(path_query) = self.path_query(cx) {
            return self.path_rows(entry, &path_query, cx);
        }
        let query = self.query(cx);
        if !query.is_empty() {
            return self.search_rows(entry, &query);
        }
        let key = server_key(entry);
        let options: RemoteConnectionOptions = entry.connection().into_owned().into();
        let is_ssh = matches!(options, RemoteConnectionOptions::Ssh(_));
        let saved = saved_projects(entry);
        let home = self.home_dir(&key);
        let root = self.resolved_root(entry);
        let browser = self.browsers.get(&key);

        let saved_row = |project_ix: usize, project: &RemoteProject, detail: String| {
            self.saved_row(&key, is_ssh, project_ix, project, detail)
        };
        let saved_path = |project: &RemoteProject| -> Option<String> {
            match project.paths.as_slice() {
                [path] => Some(browser::normalize_path(path)),
                _ => None,
            }
        };
        let by_recency = |a: &EntryRow, b: &EntryRow| {
            b.last_opened
                .cmp(&a.last_opened)
                .then_with(|| a.name.cmp(&b.name))
        };

        let mut rows = Vec::new();

        if let Some(dir) = browser.and_then(|browser| browser.current_dir.clone()) {
            rows.push(Row::Entry(EntryRow {
                can_enter: false,
                this_folder: true,
                ..self.folder_row(&key, saved, dir.clone())
            }));
            if let Some(editor) = &self.new_folder {
                rows.push(Row::NewFolder(editor.clone()));
            }
            self.push_listing_rows(&mut rows, &key, &dir, saved, false, "", browser, cx);
            return rows;
        }

        let mut recent = Vec::new();
        let mut elsewhere = Vec::new();
        for (project_ix, project) in saved.iter().enumerate() {
            let project = &project.project;
            let path = saved_path(project);
            match (&root, &path) {
                (Some(root), Some(path)) if path == root => {
                    recent.push(saved_row(project_ix, project, String::new()));
                }
                (Some(root), Some(path)) if browser::is_under(root, path) => {
                    // A folder right inside the root needs no path next to its name.
                    let relative = browser::relative_to(root, path)
                        .filter(|relative| relative.contains(['/', '\\']))
                        .unwrap_or("")
                        .to_string();
                    recent.push(saved_row(project_ix, project, relative));
                }
                (Some(_), _) => {
                    let detail = match &path {
                        Some(path) if home.as_deref() == Some(path.as_str()) => path.clone(),
                        Some(path) => browser::display_with_home(path, home.as_deref()),
                        None => project.paths.join(", "),
                    };
                    elsewhere.push(saved_row(project_ix, project, detail));
                }
                (None, _) => {
                    let detail = match &path {
                        Some(path) => browser::display_with_home(path, home.as_deref()),
                        None => project.paths.join(", "),
                    };
                    recent.push(saved_row(project_ix, project, detail));
                }
            }
        }
        recent.sort_by(by_recency);
        elsewhere.sort_by(by_recency);

        if !recent.is_empty() {
            let meta = root
                .as_deref()
                .map(|root| format!("under {}", browser::display_with_home(root, home.as_deref())));
            rows.push(Row::Section {
                title: "Recent".into(),
                meta: meta.map(SharedString::from),
            });
            rows.extend(recent.into_iter().map(Row::Entry));
        }

        if is_ssh {
            let title = match &root {
                Some(root) => format!(
                    "Folders in {}",
                    browser::display_with_home(root, home.as_deref())
                ),
                None => "Folders".to_string(),
            };
            let meta = root
                .as_deref()
                .and_then(|root| self.cache.server(&key)?.dirs.get(root))
                .map(|cached| SharedString::from(browser::listed_ago(cached.listed_at)));
            rows.push(Row::Section {
                title: title.into(),
                meta,
            });
            if let Some(editor) = &self.new_folder {
                rows.push(Row::NewFolder(editor.clone()));
            }
            match &root {
                Some(root) => {
                    self.push_listing_rows(&mut rows, &key, root, saved, true, "", browser, cx)
                }
                None => {
                    self.push_connection_rows(&mut rows, browser, cx);
                    if browser.is_none_or(|browser| {
                        matches!(browser.status, ConnectionStatus::NotConnected)
                    }) {
                        rows.push(Row::Connect);
                    }
                }
            }
        }

        if !elsewhere.is_empty() {
            rows.push(Row::Section {
                title: format!("Elsewhere on {}", entry.display_host()).into(),
                meta: None,
            });
            rows.extend(elsewhere.into_iter().map(Row::Entry));
        }
        rows
    }

    fn saved_row(
        &self,
        key: &str,
        is_ssh: bool,
        project_ix: usize,
        project: &RemoteProject,
        detail: String,
    ) -> EntryRow {
        let paths: Vec<String> = project
            .paths
            .iter()
            .map(|path| browser::normalize_path(path))
            .collect();
        let name = paths
            .iter()
            .map(|path| browser::file_name(path).to_string())
            .collect::<Vec<_>>()
            .join(", ");
        EntryRow {
            server: self.selected_server,
            saved: Some(project_ix),
            name: name.into(),
            detail: detail.into(),
            last_opened: self.last_opened(key, &paths),
            open_in: self.open_marker(key, &paths),
            can_enter: is_ssh && paths.len() == 1,
            this_folder: false,
            paths,
            highlights: Vec::new(),
            server_label: None,
        }
    }

    /// A row for a folder of the selected server, marked as saved when it is
    /// one of the server's projects.
    fn folder_row(&self, key: &str, saved: &[ProjectEntry], path: String) -> EntryRow {
        let saved_ix = saved.iter().position(|project| {
            matches!(project.project.paths.as_slice(), [saved] if browser::normalize_path(saved) == path)
        });
        let name = browser::file_name(&path).to_string();
        let paths = vec![path];
        EntryRow {
            server: self.selected_server,
            saved: saved_ix,
            name: name.into(),
            detail: SharedString::default(),
            last_opened: self.last_opened(key, &paths),
            open_in: self.open_marker(key, &paths),
            can_enter: true,
            this_folder: false,
            paths,
            highlights: Vec::new(),
            server_label: None,
        }
    }

    /// Rows for the folders of `dir` that match `filter`: the cached listing,
    /// with saved projects shown as such, plus the connection state when
    /// nothing is cached yet.
    fn push_listing_rows(
        &self,
        rows: &mut Vec<Row>,
        key: &str,
        dir: &str,
        saved: &[ProjectEntry],
        skip_saved: bool,
        filter: &str,
        browser: Option<&ServerBrowser>,
        cx: &App,
    ) {
        self.push_connection_rows(rows, browser, cx);
        if let Some(error) = browser.and_then(|browser| browser.listing_error.clone()) {
            rows.push(Row::Error(error.into()));
        }
        let cached = self.cache.server(key).and_then(|cache| cache.dirs.get(dir));
        let not_connected =
            browser.is_none_or(|browser| matches!(browser.status, ConnectionStatus::NotConnected));
        let Some(cached) = cached else {
            if not_connected {
                rows.push(Row::Connect);
            } else if browser.is_some_and(|browser| browser.listing_task.is_some()) {
                rows.push(Row::Status("Listing folders…".into()));
            }
            return;
        };
        // A server that asks for a password or a host key doesn't connect on
        // its own, so its cached folders come with a way to connect.
        if not_connected && self.cache.server(key).is_some_and(|cache| cache.needs_prompt) {
            rows.push(Row::Connect);
        }
        let matches: Vec<(usize, Vec<usize>)> = if filter.is_empty() {
            (0..cached.folders.len()).map(|ix| (ix, Vec::new())).collect()
        } else {
            filter::match_names(cached.folders.iter().map(String::as_str), filter)
        };
        if cached.folders.is_empty() {
            rows.push(Row::Note("No folders here".into()));
        } else if matches.is_empty() {
            rows.push(Row::Note("No folder here matches".into()));
        }
        for (ix, highlights) in matches {
            let Some(folder) = cached.folders.get(ix) else {
                continue;
            };
            let row = self.folder_row(key, saved, browser::join(dir, folder));
            if skip_saved && row.saved.is_some() {
                continue;
            }
            rows.push(Row::Entry(EntryRow { highlights, ..row }));
        }
    }

    fn push_connection_rows(
        &self,
        rows: &mut Vec<Row>,
        browser: Option<&ServerBrowser>,
        cx: &App,
    ) {
        match browser.map(|browser| &browser.status) {
            Some(ConnectionStatus::Connecting { prompt, .. }) => {
                let state = prompt.read(cx);
                if state.is_prompting() || state.status_message().is_some() {
                    rows.push(Row::Prompt(prompt.clone()));
                } else {
                    rows.push(Row::Status("Connecting…".into()));
                }
            }
            Some(ConnectionStatus::Failed(error)) => {
                rows.push(Row::Error(error.clone().into()));
                rows.push(Row::Connect);
            }
            _ => {}
        }
    }

    /// Rows for a typed path: the folder itself while nothing follows the
    /// last separator, then its folders that match the rest.
    fn path_rows(&self, entry: &RemoteEntry, path_query: &PathQuery, cx: &App) -> Vec<Row> {
        let key = server_key(entry);
        let saved = saved_projects(entry);
        let browser = self.browsers.get(&key);
        let mut rows = Vec::new();
        // A folder that couldn't be listed, as one that doesn't exist, isn't
        // offered to open, which would also save it as a project.
        let unlisted = browser.is_some_and(|browser| {
            browser.listing_error.is_some() && browser.listing_task.is_none()
        }) && self
            .cache
            .server(&key)
            .is_none_or(|cache| !cache.dirs.contains_key(&path_query.dir));
        if path_query.last.is_empty() && !unlisted {
            rows.push(Row::Entry(EntryRow {
                can_enter: false,
                this_folder: true,
                ..self.folder_row(&key, saved, path_query.dir.clone())
            }));
        }
        self.push_listing_rows(
            &mut rows,
            &key,
            &path_query.dir,
            saved,
            false,
            &path_query.last,
            browser,
            cx,
        );
        rows
    }

    /// Rows for a typed query: the folders of the shown directory, then the
    /// saved projects and earlier listed folders elsewhere on this server,
    /// then the saved projects of the other servers.
    fn search_rows(&self, entry: &RemoteEntry, query: &str) -> Vec<Row> {
        const ELSEWHERE_LIMIT: usize = 8;
        let key = server_key(entry);
        let saved = saved_projects(entry);
        let is_ssh = ssh_options(entry).is_some();
        let home = self.home_dir(&key);
        let server_cache = self.cache.server(&key);
        let shown_dir = self.listing_dir(entry).filter(|_| is_ssh);
        let mut rows = Vec::new();
        let mut seen: HashSet<String> = HashSet::default();

        if let Some(dir) = &shown_dir
            && let Some(cached) = server_cache.and_then(|cache| cache.dirs.get(dir))
        {
            let matches = filter::match_names(cached.folders.iter().map(String::as_str), query);
            let dir_name = if home.as_deref() == Some(dir.as_str()) {
                "~"
            } else {
                browser::file_name(dir)
            };
            rows.push(Row::Section {
                title: format!("In {dir_name}").into(),
                meta: Some(
                    format!("{} of {} folders", matches.len(), cached.folders.len()).into(),
                ),
            });
            if matches.is_empty() {
                rows.push(Row::Note("No folder here matches".into()));
            }
            for (ix, highlights) in matches {
                let Some(folder) = cached.folders.get(ix) else {
                    continue;
                };
                let path = browser::join(dir, folder);
                seen.insert(path.clone());
                rows.push(Row::Entry(EntryRow {
                    highlights,
                    ..self.folder_row(&key, saved, path)
                }));
            }
        }

        let mut candidates = Vec::new();
        for (project_ix, project) in saved.iter().enumerate() {
            let row = self.saved_row(&key, is_ssh, project_ix, &project.project, String::new());
            if row.paths.iter().any(|path| seen.contains(path)) {
                continue;
            }
            seen.extend(row.paths.iter().cloned());
            let detail = match row.paths.as_slice() {
                [path] => browser::parent(path)
                    .map(|parent| browser::display_with_home(&parent, home.as_deref()))
                    .unwrap_or_default(),
                paths => paths.join(", "),
            };
            candidates.push(EntryRow {
                detail: detail.into(),
                ..row
            });
        }
        if is_ssh && let Some(server_cache) = server_cache {
            for (dir, cached) in &server_cache.dirs {
                if shown_dir.as_ref() == Some(dir) {
                    continue;
                }
                for folder in &cached.folders {
                    let path = browser::join(dir, folder);
                    if !seen.insert(path.clone()) {
                        continue;
                    }
                    candidates.push(EntryRow {
                        detail: browser::display_with_home(dir, home.as_deref()).into(),
                        ..self.folder_row(&key, saved, path)
                    });
                }
            }
        }
        let elsewhere = filter::match_names(candidates.iter().map(|row| row.name.as_ref()), query);
        if !elsewhere.is_empty() {
            rows.push(Row::Section {
                title: format!("Elsewhere on {}", entry.display_host()).into(),
                meta: None,
            });
            for (ix, highlights) in elsewhere.into_iter().take(ELSEWHERE_LIMIT) {
                if let Some(row) = candidates.get(ix) {
                    rows.push(Row::Entry(EntryRow {
                        highlights,
                        ..row.clone()
                    }));
                }
            }
        }

        let mut others = Vec::new();
        for filtered in self.state.filtered_servers.iter().flatten() {
            if filtered.server_index == self.selected_server {
                continue;
            }
            let Some(other) = self.state.servers.get(filtered.server_index) else {
                continue;
            };
            if filtered.project_matches.is_empty() {
                others.push(Row::ServerHit {
                    server: filtered.server_index,
                    highlights: filtered.host_positions.clone(),
                });
                continue;
            }
            let other_key = server_key(other);
            let other_saved = saved_projects(other);
            for project_match in &filtered.project_matches {
                let Some(project) = other_saved.get(project_match.project_index) else {
                    continue;
                };
                let paths: Vec<String> = project
                    .project
                    .paths
                    .iter()
                    .map(|path| browser::normalize_path(path))
                    .collect();
                others.push(Row::Entry(EntryRow {
                    server: filtered.server_index,
                    saved: Some(project_match.project_index),
                    name: project.project.paths.join(", ").into(),
                    detail: SharedString::default(),
                    last_opened: self.last_opened(&other_key, &paths),
                    open_in: self.open_marker(&other_key, &paths),
                    can_enter: false,
                    this_folder: false,
                    paths,
                    highlights: project_match.path_positions.clone(),
                    server_label: Some(other.display_host().to_string().into()),
                }));
            }
        }
        if !others.is_empty() {
            rows.push(Row::Section {
                title: "Saved projects on other servers".into(),
                meta: None,
            });
            rows.extend(others);
        }
        if rows.is_empty() {
            rows.push(Row::Section {
                title: "No matches".into(),
                meta: None,
            });
        }
        rows
    }

    fn ensure_row_selection(&mut self, cx: &App) {
        let rows = self.rows(cx);
        if let Some(paths) = &self.selected_paths
            && let Some(ix) = rows
                .iter()
                .position(|row| matches!(row, Row::Entry(entry) if entry.paths == *paths))
        {
            self.selected_row = ix;
            return;
        }
        if !rows.get(self.selected_row).is_some_and(Row::is_selectable) {
            self.selected_row = rows.iter().position(Row::is_selectable).unwrap_or(0);
        }
        // A wanted entry that is still being listed stays wanted, so the
        // selection moves to it once the listing arrives.
        if self.selected_paths.is_none() {
            self.remember_selection(&rows);
        }
    }

    fn remember_selection(&mut self, rows: &[Row]) {
        self.selected_paths = match rows.get(self.selected_row) {
            Some(Row::Entry(entry)) => Some(entry.paths.clone()),
            _ => None,
        };
    }

    fn move_row(&mut self, delta: isize, cx: &App) {
        let rows = self.rows(cx);
        let selectable: Vec<usize> = rows
            .iter()
            .enumerate()
            .filter(|(_, row)| row.is_selectable())
            .map(|(ix, _)| ix)
            .collect();
        if selectable.is_empty() {
            return;
        }
        let position = selectable
            .iter()
            .position(|ix| *ix == self.selected_row)
            .unwrap_or(0) as isize;
        let next = (position + delta).clamp(0, selectable.len() as isize - 1) as usize;
        self.selected_row = selectable[next];
        self.remember_selection(&rows);
        self.list_scroll_handle.scroll_to_item(self.selected_row);
    }

    /// Only the connection prompt this draw shows holds the keys while it
    /// asks (`RemoteConnectionPrompt::holds_the_keys`): the selected host's,
    /// or the one of the server being added. Another host's that still asks
    /// holds none until it shows again, as when you select its host again.
    fn mark_shown_prompt(&self, cx: &mut Context<Self>) {
        let shown = match &self.mode {
            Mode::Default => self.selected_server_key().and_then(|key| {
                match &self.browsers.get(&key)?.status {
                    ConnectionStatus::Connecting { prompt, .. } => Some(prompt.clone()),
                    _ => None,
                }
            }),
            Mode::CreateRemoteServer(state) => state.ssh_prompt.clone(),
            #[cfg(target_os = "windows")]
            Mode::AddWslDistro(state) => state.connection_prompt.clone(),
            _ => None,
        };
        let mut prompts: Vec<Entity<RemoteConnectionPrompt>> = self
            .browsers
            .values()
            .filter_map(|browser| match &browser.status {
                ConnectionStatus::Connecting { prompt, .. } => Some(prompt.clone()),
                _ => None,
            })
            .collect();
        prompts.extend(shown.clone());
        for prompt in prompts {
            let shows = shown.as_ref() == Some(&prompt);
            let workspace = self.workspace.clone();
            prompt.update(cx, |prompt, _| {
                if shows {
                    prompt.show_on(workspace)
                } else {
                    prompt.hide()
                }
            });
        }
    }

    fn select_server(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        if ix >= self.state.servers.len() {
            return;
        }
        self.selected_server = ix;
        self.drop_new_folder(window, cx);
        self.selected_row = 0;
        self.selected_paths = None;
        self.refresh_open_projects(window, cx);
        // Wait until the selection rests on a server, so arrowing through the
        // list does not open a connection to each one.
        self.auto_connect_task = cx.spawn_in(window, async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(400))
                .await;
            this.update_in(cx, |this, window, cx| {
                if this.selected_server == ix {
                    this.maybe_auto_connect(window, cx);
                }
            })
            .ok();
        });
        self.ensure_listing(cx);
        self.ensure_row_selection(cx);
        cx.notify();
    }

    /// Starts on the server of the current window's project when there is one.
    fn select_initial_server(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let current = self.workspace.upgrade().and_then(|workspace| {
            workspace
                .read(cx)
                .project()
                .read(cx)
                .remote_connection_options(cx)
        });
        let ix = current
            .map(|options| server_key_for_options(&options))
            .and_then(|key| {
                self.state
                    .servers
                    .iter()
                    .position(|server| server_key(server) == key)
            })
            .unwrap_or(0);
        self.select_server(ix, window, cx);
    }

    /// Servers that connected without a prompt before are listed again on
    /// their own; the others wait for the Connect button.
    fn maybe_auto_connect(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !matches!(self.mode, Mode::Default) {
            return;
        }
        let Some(entry) = self.selected_entry().cloned() else {
            return;
        };
        if ssh_options(&entry).is_none() {
            return;
        }
        let key = server_key(&entry);
        let Some(cache) = self.cache.server(&key) else {
            return;
        };
        if cache.needs_prompt {
            return;
        }
        let browser = self
            .browsers
            .entry(key)
            .or_insert_with(ServerBrowser::new);
        if browser.auto_connect_tried
            || !matches!(browser.status, ConnectionStatus::NotConnected)
        {
            return;
        }
        browser.auto_connect_tried = true;
        self.connect_selected(window, cx);
    }

    fn connect_selected(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(entry) = self.selected_entry().cloned() else {
            return;
        };
        let Some(options) = ssh_options(&entry) else {
            return;
        };
        // A host that only comes from ~/.ssh/config gets its settings entry
        // first, so its projects and root have somewhere to be saved.
        if let RemoteEntry::SshConfig { host } = &entry {
            let host = host.clone();
            self.create_host_from_ssh_config(&host, cx);
            self.refresh_servers(cx);
        }
        let key = server_key(&entry);
        let prompt = cx.new(|cx| {
            RemoteConnectionPrompt::new(
                options.connection_string(),
                options.nickname.clone(),
                false,
                false,
                window,
                cx,
            )
        });
        // The dialog shows it on its project, where it holds the keys while
        // the host asks (see `RemoteConnectionPrompt::holds_the_keys`).
        prompt.update(cx, |prompt, _| prompt.show_on(self.workspace.clone()));
        let connecting = connect(
            ConnectionIdentifier::setup(),
            RemoteConnectionOptions::Ssh(options),
            prompt.clone(),
            window,
            cx,
        );
        let task = cx.spawn_in(window, {
            let key = key.clone();
            let prompt = prompt.clone();
            async move |this, cx| {
                let result = connecting.await;
                this.update_in(cx, |this, window, cx| {
                    this.cache.server_mut(&key).needs_prompt = prompt.read(cx).prompted();
                    this.cache.save().log_err();
                    let Some(browser) = this.browsers.get_mut(&key) else {
                        return;
                    };
                    match result {
                        Ok(Some(client)) => {
                            let Some(app_state) = this
                                .workspace
                                .read_with(cx, |workspace, _| workspace.app_state().clone())
                                .log_err()
                            else {
                                return;
                            };
                            let project = Project::remote(
                                client.clone(),
                                app_state.client.clone(),
                                app_state.node_runtime.clone(),
                                app_state.user_store.clone(),
                                app_state.languages.clone(),
                                app_state.fs.clone(),
                                true,
                                cx,
                            );
                            browser.status = ConnectionStatus::Connected { client, project };
                            this.resolve_home_and_list(&key, cx);
                        }
                        Ok(None) => browser.status = ConnectionStatus::NotConnected,
                        Err(error) => browser.status = ConnectionStatus::Failed(format!("{error:#}")),
                    }
                    if matches!(this.mode, Mode::Default) {
                        this.focus_handle(cx).focus(window, cx);
                    }
                    this.ensure_row_selection(cx);
                    cx.notify();
                })
                .ok();
            }
        });
        let browser = self
            .browsers
            .entry(key)
            .or_insert_with(ServerBrowser::new);
        browser.status = ConnectionStatus::Connecting {
            prompt,
            _task: task,
        };
        browser.listing_error = None;
        self.ensure_row_selection(cx);
        cx.notify();
    }

    fn resolve_home_and_list(&mut self, key: &str, cx: &mut Context<Self>) {
        let Some(project) = self
            .browsers
            .get(key)
            .and_then(|browser| browser.project().cloned())
        else {
            return;
        };
        let key = key.to_string();
        cx.spawn(async move |this, cx| {
            let home = project
                .read_with(cx, |project, cx| project.resolve_abs_path("~", cx))
                .await
                .and_then(|path| path.into_abs_path());
            this.update(cx, |this, cx| {
                if let Some(home) = home {
                    this.cache.server_mut(&key).home = Some(browser::normalize_path(&home));
                }
                if this.selected_server_key().as_deref() == Some(key.as_str())
                    && let Some(dir) = this.shown_dir(cx)
                {
                    this.list_dir(&key, dir, cx);
                }
                cx.notify();
            })
            .ok()
        })
        .detach();
    }

    /// Lists the shown directory when it has no cached listing yet. A listing
    /// still running for a folder the user has left is replaced.
    fn ensure_listing(&mut self, cx: &mut Context<Self>) {
        let Some(key) = self.selected_server_key() else {
            return;
        };
        let Some(dir) = self.shown_dir(cx) else {
            return;
        };
        let cached = self
            .cache
            .server(&key)
            .is_some_and(|cache| cache.dirs.contains_key(&dir));
        let connected = self
            .browsers
            .get(&key)
            .is_some_and(|browser| browser.project().is_some());
        if connected && !cached {
            self.list_dir(&key, dir, cx);
        }
    }

    fn list_dir(&mut self, key: &str, dir: String, cx: &mut Context<Self>) {
        let Some(browser) = self.browsers.get_mut(key) else {
            return;
        };
        let Some(project) = browser.project().cloned() else {
            return;
        };
        let listing = DirectoryLister::Project(project).list_directory(dir.clone(), cx);
        let key = key.to_string();
        browser.listing_task = Some(cx.spawn(async move |this, cx| {
            let result = listing.await;
            this.update(cx, |this, cx| {
                match result {
                    Ok(items) => {
                        let mut folders: Vec<String> = items
                            .into_iter()
                            .filter(|item| item.is_dir)
                            .filter_map(|item| {
                                item.path
                                    .file_name()
                                    .map(|name| name.to_string_lossy().into_owned())
                            })
                            .filter(|name| !name.starts_with('.'))
                            .collect();
                        folders.sort_by_key(|name| name.to_lowercase());
                        this.cache.server_mut(&key).dirs.insert(
                            dir,
                            CachedDir {
                                folders,
                                listed_at: browser::now_unix(),
                            },
                        );
                        this.cache.save().log_err();
                        if let Some(browser) = this.browsers.get_mut(&key) {
                            browser.listing_error = None;
                        }
                    }
                    Err(error) => {
                        // A typed path with a typo is the usual cause, and the
                        // server's message names its request.
                        let error = format!("{error:#}");
                        let missing =
                            error.contains("(os error 2)") || error.contains("(os error 3)");
                        let error = if missing {
                            format!("{dir} doesn't exist")
                        } else {
                            error
                        };
                        if let Some(browser) = this.browsers.get_mut(&key) {
                            browser.listing_error = Some(error);
                        }
                    }
                }
                if let Some(browser) = this.browsers.get_mut(&key) {
                    browser.listing_task = None;
                }
                this.ensure_row_selection(cx);
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }

    fn list_shown_dir(&mut self, cx: &mut Context<Self>) {
        let Some(key) = self.selected_server_key() else {
            return;
        };
        if let Some(dir) = self.shown_dir(cx) {
            self.list_dir(&key, dir, cx);
        }
    }

    /// Shows `dir` in the right pane; the root shows the start view. The
    /// selection lands on the folder we came from when going up, otherwise
    /// on the folder itself.
    fn show_dir(&mut self, dir: String, window: &mut Window, cx: &mut Context<Self>) {
        let Some(entry) = self.selected_entry().cloned() else {
            return;
        };
        let key = server_key(&entry);
        let root = self.resolved_root(&entry);
        let previous = self.shown_dir(cx);
        let browser = self
            .browsers
            .entry(key)
            .or_insert_with(ServerBrowser::new);
        browser.current_dir = if root.as_deref() == Some(dir.as_str()) {
            None
        } else {
            Some(dir.clone())
        };
        browser.listing_error = None;
        let came_from = previous.as_deref().and_then(|previous| {
            let first = browser::relative_to(&dir, previous)?
                .split(['/', '\\'])
                .next()?;
            Some(browser::join(&dir, first))
        });
        self.drop_new_folder(window, cx);
        if !self.query(cx).is_empty() {
            self.query_editor
                .update(cx, |editor, cx| editor.clear(window, cx));
            self.state.filtered_servers = None;
        }
        self.pane_focus = PaneFocus::Projects;
        self.selected_row = 0;
        self.selected_paths = Some(vec![came_from.unwrap_or(dir)]);
        self.ensure_listing(cx);
        self.ensure_row_selection(cx);
        cx.notify();
    }

    fn enter_selected_folder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let rows = self.rows(cx);
        let Some(Row::Entry(entry)) = rows.get(self.selected_row) else {
            return;
        };
        if !entry.can_enter || entry.server != self.selected_server {
            return;
        }
        let Some(path) = entry.paths.first().cloned() else {
            return;
        };
        self.show_dir(path.clone(), window, cx);
        // Entering lists the folder again, so the pane shows what is there now.
        if let Some(key) = self.selected_server_key() {
            self.list_dir(&key, path, cx);
        }
    }

    /// Goes up one folder, past the root too. Returns false at the top. A
    /// typed path shows its own folder, and goes up from there.
    fn leave_folder(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(dir) = self.shown_dir(cx) else {
            return false;
        };
        let Some(parent) = browser::parent(&dir) else {
            return false;
        };
        self.show_dir(parent, window, cx);
        true
    }

    /// Replaces the typed path with the selected folder, so the next
    /// keystrokes filter inside it.
    fn complete_path(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let rows = self.rows(cx);
        let Some(Row::Entry(entry)) = rows.get(self.selected_row) else {
            return false;
        };
        if entry.this_folder {
            return false;
        }
        let Some(path) = entry.paths.first() else {
            return false;
        };
        let home = self
            .selected_server_key()
            .and_then(|key| self.home_dir(&key));
        let shown = if self.query(cx).starts_with('~') {
            browser::display_with_home(path, home.as_deref())
        } else {
            path.clone()
        };
        let text = format!("{shown}{}", browser::separator(path));
        self.query_editor.update(cx, |editor, cx| {
            editor.set_text(text, window, cx);
            editor.move_to_end(&editor::actions::MoveToEnd, window, cx);
        });
        true
    }

    fn active_prompt(&self, cx: &App) -> Option<Entity<RemoteConnectionPrompt>> {
        let key = self.selected_server_key()?;
        match &self.browsers.get(&key)?.status {
            ConnectionStatus::Connecting { prompt, .. } if prompt.read(cx).is_prompting() => {
                Some(prompt.clone())
            }
            _ => None,
        }
    }

    /// Drops a connection attempt that is waiting for the user's answer.
    /// Dropping the task cancels it; the host is remembered as one that asks.
    fn cancel_prompted_connection(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(key) = self.selected_server_key() else {
            return false;
        };
        if self.active_prompt(cx).is_none() {
            return false;
        }
        if let Some(browser) = self.browsers.get_mut(&key) {
            browser.status = ConnectionStatus::NotConnected;
        }
        self.cache.server_mut(&key).needs_prompt = true;
        self.cache.save().log_err();
        self.ensure_row_selection(cx);
        true
    }

    fn confirm_default(&mut self, secondary: bool, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(prompt) = self.active_prompt(cx)
            && prompt.read(cx).is_focused(window, cx)
        {
            prompt.update(cx, |prompt, cx| prompt.confirm(window, cx));
            return;
        }
        if let Some(editor) = self.new_folder.clone()
            && editor.focus_handle(cx).is_focused(window)
        {
            self.create_folder(editor, window, cx);
            return;
        }
        if self.pane_focus == PaneFocus::Servers {
            self.pane_focus = PaneFocus::Projects;
            self.ensure_row_selection(cx);
            cx.notify();
            return;
        }
        let rows = self.rows(cx);
        match rows.get(self.selected_row) {
            Some(Row::Entry(entry)) => self.open_entry(entry.clone(), secondary, window, cx),
            Some(Row::Connect) => self.connect_selected(window, cx),
            Some(Row::ServerHit { server, .. }) => {
                let server = *server;
                self.selected_paths = None;
                self.query_editor
                    .update(cx, |editor, cx| editor.clear(window, cx));
                self.state.filtered_servers = None;
                self.select_server(server, window, cx);
            }
            _ => {}
        }
    }

    fn open_entry(
        &mut self,
        entry: EntryRow,
        secondary: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(server) = self.state.servers.get(entry.server).cloned() else {
            return;
        };
        let RemoteEntry::Project {
            connection, index, ..
        } = &server
        else {
            return;
        };
        let paths = entry.paths.clone();
        if entry.saved.is_none() {
            self.save_project(*index, paths.clone(), cx);
        }
        let key = server_key(&server);
        let connected_project = self
            .browsers
            .get(&key)
            .and_then(|browser| browser.project().cloned());
        let wants_new_window = self.create_new_window != secondary;
        match connected_project {
            Some(project) if entry.open_in == OpenMarker::Closed && !wants_new_window => {
                let options: RemoteConnectionOptions = connection.clone().into();
                self.open_with_connection(options, project, paths, window, cx);
            }
            _ => self.open_remote_project_entry(
                *index,
                RemoteProject { paths },
                connection.clone(),
                secondary,
                window,
                cx,
            ),
        }
    }

    /// Opens `paths` in this window through the connection the pane already
    /// holds, so the project appears without a second SSH handshake.
    fn open_with_connection(
        &mut self,
        connection_options: RemoteConnectionOptions,
        project: Entity<Project>,
        paths: Vec<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(app_state) = self
            .workspace
            .read_with(cx, |workspace, _| workspace.app_state().clone())
            .log_err()
        else {
            return;
        };
        let paths: Vec<PathBuf> = paths.iter().map(PathBuf::from).collect();
        cx.emit(DismissEvent);
        cx.spawn_in(window, async move |_, cx| {
            let window = cx
                .window_handle()
                .downcast::<MultiWorkspace>()
                .context("the current window has no workspace")?;
            open_remote_project_with_existing_connection(
                connection_options,
                project,
                paths,
                app_state,
                window,
                None,
                None,
                cx,
            )
            .await?;
            anyhow::Ok(())
        })
        .detach_and_prompt_err("Failed to open project", window, cx, |_, _, _| None);
    }

    fn save_project(&mut self, index: ServerIndex, paths: Vec<String>, cx: &mut Context<Self>) {
        self.update_settings_file(cx, move |remote, _| {
            let project = RemoteProject { paths };
            match index {
                ServerIndex::Ssh(index) => {
                    if let Some(server) = remote
                        .ssh_connections
                        .as_mut()
                        .and_then(|connections| connections.get_mut(index.0))
                    {
                        server.projects.insert(project);
                    }
                }
                ServerIndex::Wsl(index) => {
                    if let Some(server) = remote
                        .wsl_connections
                        .as_mut()
                        .and_then(|connections| connections.get_mut(index.0))
                    {
                        server.projects.insert(project);
                    }
                }
            }
        });
    }

    /// Saved project paths used to end in `/./` and some folders were saved
    /// twice; rewrite them once so the list and the settings file agree.
    fn normalize_saved_projects(&mut self, cx: &mut Context<Self>) {
        let needs_cleanup = RemoteSettings::get_global(cx).ssh_connections().any(|connection| {
            connection.projects.iter().any(|project| {
                project
                    .paths
                    .iter()
                    .any(|path| browser::normalize_path(path) != *path)
            })
        });
        if !needs_cleanup {
            return;
        }
        self.update_settings_file(cx, |remote, _| {
            let Some(connections) = remote.ssh_connections.as_mut() else {
                return;
            };
            for connection in connections {
                connection.projects = connection
                    .projects
                    .iter()
                    .map(|project| RemoteProject {
                        paths: project
                            .paths
                            .iter()
                            .map(|path| browser::normalize_path(path))
                            .collect(),
                    })
                    .collect();
            }
        });
    }

    fn set_root(&mut self, root: Option<String>, cx: &mut Context<Self>) {
        let Some(entry) = self.selected_entry().cloned() else {
            return;
        };
        let RemoteEntry::Project {
            index: ServerIndex::Ssh(index),
            ..
        } = entry
        else {
            return;
        };
        let key = server_key(&entry);
        let home = self.home_dir(&key);
        let value = root
            .as_deref()
            .map(|root| browser::display_with_home(root, home.as_deref()));
        if let Some(browser) = self.browsers.get_mut(&key) {
            browser.current_dir = None;
        }
        self.selected_row = 0;
        self.selected_paths = None;
        // A fresh listing of the new root, since the settings update that
        // moves the pane there arrives a moment later.
        if let Some(new_root) = root.or(home) {
            self.list_dir(&key, new_root, cx);
        }
        self.update_settings_file(cx, move |remote, _| {
            if let Some(connection) = remote
                .ssh_connections
                .as_mut()
                .and_then(|connections| connections.get_mut(index.0))
            {
                connection.projects_root = value;
            }
        });
    }

    fn view_selected_server_options(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(RemoteEntry::Project {
            connection, index, ..
        }) = self.selected_entry().cloned()
        else {
            return;
        };
        self.view_server_options((index, connection.into()), window, cx);
    }

    /// The old path prompt, for folders outside the listed tree. It reuses the
    /// pane's connection when there is one.
    fn open_folder_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(entry) = self.selected_entry().cloned() else {
            return;
        };
        if let RemoteEntry::SshConfig { host } = &entry {
            let options: RemoteConnectionOptions = entry.connection().into_owned().into();
            let index = self.create_host_from_ssh_config(host, cx);
            self.create_remote_project(index.into(), options, window, cx);
            return;
        }
        let RemoteEntry::Project {
            connection, index, ..
        } = &entry
        else {
            return;
        };
        let options: RemoteConnectionOptions = connection.clone().into();
        let key = server_key(&entry);
        let project = self
            .browsers
            .get(&key)
            .and_then(|browser| browser.project().cloned());
        match project {
            Some(project) => {
                let path_style = project.read(cx).path_style(cx);
                let mut start = self
                    .shown_dir(cx)
                    .or_else(|| self.home_dir(&key))
                    .unwrap_or_else(|| match path_style {
                        PathStyle::Unix => "/".to_string(),
                        PathStyle::Windows => "C:\\".to_string(),
                    });
                let separator = path_style.primary_separator();
                if !start.ends_with(separator) {
                    start.push_str(separator);
                }
                let picker = ProjectPicker::new(
                    self.create_new_window,
                    *index,
                    options,
                    project,
                    RemotePathBuf::new(start, path_style),
                    self.workspace.clone(),
                    window,
                    cx,
                );
                self.mode = Mode::ProjectPicker(picker);
                self.focus_handle(cx).focus(window, cx);
                cx.notify();
            }
            None => self.create_remote_project(*index, options, window, cx),
        }
    }

    fn create_folder(&mut self, editor: Entity<Editor>, window: &mut Window, cx: &mut Context<Self>) {
        let name = editor
            .read(cx)
            .text(cx)
            .trim()
            .trim_matches(['/', '\\'])
            .to_string();
        if name.is_empty() {
            return;
        }
        let Some(entry) = self.selected_entry().cloned() else {
            return;
        };
        let key = server_key(&entry);
        let Some(dir) = self.listing_dir(&entry) else {
            return;
        };
        let Some(client) = self
            .browsers
            .get(&key)
            .and_then(|browser| browser.client().cloned())
        else {
            return;
        };
        let path = browser::join(&dir, &name);
        let command = {
            let client = client.read(cx);
            if client.remote_platform().os.is_windows() {
                let script = format!(
                    "New-Item -ItemType Directory -Force -LiteralPath '{}' | Out-Null",
                    path.replace('\'', "''")
                );
                client.build_command(
                    Some("powershell".into()),
                    &["-NoProfile".into(), "-NonInteractive".into(), "-Command".into(), script],
                    &HashMap::default(),
                    None,
                    None,
                    Interactive::No,
                )
            } else {
                client.build_command(
                    Some("mkdir".into()),
                    &["-p".into(), "--".into(), path.clone()],
                    &HashMap::default(),
                    None,
                    None,
                    Interactive::No,
                )
            }
        };
        let Some(command) = command.log_err() else {
            return;
        };
        self.new_folder = None;
        self.focus_handle(cx).focus(window, cx);
        cx.notify();
        let server = self.selected_server;
        cx.spawn_in(window, async move |this, cx| {
            let output = cx
                .background_spawn(async move {
                    util::command::new_command(&command.program)
                        .args(&command.args)
                        .envs(&command.env)
                        .output()
                        .await
                })
                .await?;
            anyhow::ensure!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
            this.update_in(cx, |this, window, cx| {
                this.list_shown_dir(cx);
                let entry = EntryRow {
                    server,
                    saved: None,
                    name: name.into(),
                    detail: SharedString::default(),
                    paths: vec![path],
                    last_opened: None,
                    open_in: OpenMarker::Closed,
                    can_enter: true,
                    this_folder: false,
                    highlights: Vec::new(),
                    server_label: None,
                };
                this.open_entry(entry, false, window, cx);
            })?;
            anyhow::Ok(())
        })
        .detach_and_prompt_err("Could not create the folder", window, cx, |_, _, _| None);
    }

    fn query_changed(&mut self, cx: &mut Context<Self>) {
        let query = self.query(cx);
        self.pane_focus = PaneFocus::Projects;
        if query.is_empty() || self.path_query(cx).is_some() {
            self.filter_task = Task::ready(());
            self.state.filtered_servers = None;
            if !query.is_empty() {
                if let Some(browser) = self
                    .selected_server_key()
                    .and_then(|key| self.browsers.get_mut(&key))
                {
                    browser.listing_error = None;
                }
                self.selected_row = 0;
                self.selected_paths = None;
                self.ensure_listing(cx);
            } else {
                // Clearing the box keeps the selection a folder change just
                // made, which may still be listing; a search result goes.
                let shown_dir = self.shown_dir(cx);
                let keep = self
                    .selected_paths
                    .as_ref()
                    .and_then(|paths| paths.first())
                    .zip(shown_dir)
                    .is_some_and(|(path, dir)| {
                        *path == dir || browser::parent(path).as_deref() == Some(dir.as_str())
                    });
                if !keep {
                    self.selected_row = 0;
                    self.selected_paths = None;
                }
            }
            self.ensure_row_selection(cx);
            cx.notify();
            return;
        }
        self.selected_row = 0;
        self.selected_paths = None;
        self.ensure_row_selection(cx);
        cx.notify();
        let filter_data = self.state.filter_data.clone();
        let executor = cx.background_executor().clone();
        // Replacing the task drops any run for an older query, so results
        // never arrive out of order.
        self.filter_task = cx.spawn(async move |this, cx| {
            let cancel = AtomicBool::new(false);
            let Some(results) = filter::run_async(&filter_data, &query, &cancel, executor).await
            else {
                return;
            };
            this.update(cx, |this, cx| {
                this.state.filtered_servers = Some(results);
                this.ensure_row_selection(cx);
                cx.notify();
            })
            .ok();
        });
    }

    /// Lets go of the new-folder editor and returns focus to the search box
    /// when the editor had it.
    fn drop_new_folder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(editor) = self.new_folder.take()
            && editor.focus_handle(cx).is_focused(window)
        {
            self.query_editor.focus_handle(cx).focus(window, cx);
        }
    }

    fn select_next(&mut self, _: &menu::SelectNext, window: &mut Window, cx: &mut Context<Self>) {
        if !matches!(self.mode, Mode::Default) {
            cx.propagate();
            return;
        }
        match self.pane_focus {
            PaneFocus::Servers => self.select_server(self.selected_server + 1, window, cx),
            PaneFocus::Projects => self.move_row(1, cx),
        }
        cx.notify();
    }

    fn select_previous(
        &mut self,
        _: &menu::SelectPrevious,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !matches!(self.mode, Mode::Default) {
            cx.propagate();
            return;
        }
        match self.pane_focus {
            PaneFocus::Servers => {
                self.select_server(self.selected_server.saturating_sub(1), window, cx)
            }
            PaneFocus::Projects => self.move_row(-1, cx),
        }
        cx.notify();
    }

    fn select_child(&mut self, _: &menu::SelectChild, window: &mut Window, cx: &mut Context<Self>) {
        if !matches!(self.mode, Mode::Default) {
            cx.propagate();
            return;
        }
        if self.pane_focus == PaneFocus::Servers {
            self.pane_focus = PaneFocus::Projects;
            self.ensure_row_selection(cx);
            cx.notify();
            return;
        }
        if !self.query(cx).is_empty() && !self.caret_at_end_of_query(cx) {
            self.query_editor.update(cx, |editor, cx| {
                editor.move_right(&editor::actions::MoveRight, window, cx)
            });
            return;
        }
        if self.path_query(cx).is_some() {
            self.complete_path(window, cx);
        } else {
            self.enter_selected_folder(window, cx);
        }
    }

    fn select_parent(
        &mut self,
        _: &menu::SelectParent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !matches!(self.mode, Mode::Default) {
            cx.propagate();
            return;
        }
        if !self.query(cx).is_empty() {
            self.query_editor.update(cx, |editor, cx| {
                editor.move_left(&editor::actions::MoveLeft, window, cx)
            });
            return;
        }
        if self.pane_focus == PaneFocus::Projects {
            self.leave_folder(window, cx);
        }
    }

    fn delete_or_go_up(&mut self, _: &DeleteOrGoUp, window: &mut Window, cx: &mut Context<Self>) {
        if !matches!(self.mode, Mode::Default) {
            cx.propagate();
            return;
        }
        if self.query_editor.read(cx).text(cx).is_empty() {
            self.leave_folder(window, cx);
        } else {
            self.query_editor.update(cx, |editor, cx| {
                editor.backspace(&editor::actions::Backspace, window, cx)
            });
        }
    }

    fn make_default_folder(
        &mut self,
        _: &MakeDefaultFolder,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !matches!(self.mode, Mode::Default) {
            cx.propagate();
            return;
        }
        let Some(key) = self.selected_server_key() else {
            return;
        };
        // While a path is typed the pane shows that folder, which the path
        // bar offers no button for, rather than the one entered before.
        if self.path_query(cx).is_some() {
            return;
        }
        let Some(dir) = self
            .browsers
            .get(&key)
            .and_then(|browser| browser.current_dir.clone())
        else {
            return;
        };
        let is_home = self.home_dir(&key).as_deref() == Some(dir.as_str());
        self.set_root(if is_home { None } else { Some(dir) }, cx);
    }

    fn secondary_confirm(
        &mut self,
        _: &menu::SecondaryConfirm,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !matches!(self.mode, Mode::Default) {
            cx.propagate();
            return;
        }
        self.confirm_default(true, window, cx);
    }

    fn toggle_pane(&mut self, _: &TogglePane, window: &mut Window, cx: &mut Context<Self>) {
        if !matches!(self.mode, Mode::Default) {
            cx.propagate();
            return;
        }
        // While a path is typed, Tab only completes it: in the servers pane
        // the arrows would pick another server for the same path.
        if self.pane_focus == PaneFocus::Projects && self.path_query(cx).is_some() {
            self.complete_path(window, cx);
            return;
        }
        self.pane_focus = match self.pane_focus {
            PaneFocus::Servers => PaneFocus::Projects,
            PaneFocus::Projects => PaneFocus::Servers,
        };
        self.ensure_row_selection(cx);
        cx.notify();
    }

    fn new_folder(&mut self, _: &NewFolder, window: &mut Window, cx: &mut Context<Self>) {
        if !matches!(self.mode, Mode::Default) {
            cx.propagate();
            return;
        }
        let Some(key) = self.selected_server_key() else {
            return;
        };
        if self
            .browsers
            .get(&key)
            .and_then(|browser| browser.project())
            .is_none()
        {
            return;
        }
        if let Some(path_query) = self.path_query(cx) {
            self.show_dir(path_query.dir, window, cx);
        } else if !self.query(cx).is_empty() {
            self.query_editor
                .update(cx, |editor, cx| editor.clear(window, cx));
            self.state.filtered_servers = None;
        }
        let editor = cx.new(|cx| {
            let mut editor = Editor::single_line(window, cx);
            editor.set_placeholder_text("New folder name", window, cx);
            editor
        });
        editor.focus_handle(cx).focus(window, cx);
        self.new_folder = Some(editor);
        self.pane_focus = PaneFocus::Projects;
        cx.notify();
    }

    fn refresh_listing(
        &mut self,
        _: &RefreshListing,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !matches!(self.mode, Mode::Default) {
            cx.propagate();
            return;
        }
        // A server that asks for a password isn't connected on its own, and
        // the folders shown come from the cache until it is.
        let status = self
            .selected_server_key()
            .and_then(|key| self.browsers.get(&key))
            .map(|browser| &browser.status);
        match status {
            None | Some(ConnectionStatus::NotConnected | ConnectionStatus::Failed(_)) => {
                self.connect_selected(window, cx)
            }
            // A connection that is asking for a password keeps going.
            Some(ConnectionStatus::Connecting { .. }) => {}
            Some(_) => self.list_shown_dir(cx),
        }
    }

    fn render_default(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let rows = self.rows(cx);
        v_flex()
            .size_full()
            .child(self.render_search_field(cx))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .h(rems(26.))
                    .child(self.render_server_pane(window, cx))
                    .child(self.render_project_pane(&rows, window, cx)),
            )
            .child(self.render_default_footer(&rows, cx))
    }

    fn render_search_field(&self, cx: &Context<Self>) -> AnyElement {
        h_flex()
            .h(rems(2.5))
            .flex_none()
            .px_3()
            .gap_2()
            .border_b_1()
            .border_color(cx.theme().colors().border_variant)
            .child(
                Icon::new(IconName::MagnifyingGlass)
                    .size(IconSize::Small)
                    .color(Color::Muted),
            )
            .child(
                div()
                    .key_context("RemoteServerSearch")
                    .flex_1()
                    .child(self.query_editor.clone()),
            )
            .into_any_element()
    }

    fn render_server_pane(&self, _window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let (has_open_project, is_local) = Self::workspace_flags(&self.workspace, cx);
        let servers = self
            .state
            .servers
            .iter()
            .enumerate()
            .map(|(ix, entry)| {
                let key = server_key(entry);
                let connected = self
                    .browsers
                    .get(&key)
                    .is_some_and(|browser| browser.project().is_some())
                    || self.server_has_open_project(&key);
                let icon = match entry.connection().as_ref() {
                    Connection::Wsl(_) => IconName::Linux,
                    Connection::DevContainer(_) => IconName::Box,
                    Connection::Ssh(_) => IconName::Server,
                };
                let status_dot = div()
                    .size(px(7.))
                    .rounded_full()
                    .flex_none()
                    .map(|dot| {
                        if connected {
                            dot.bg(cx.theme().status().success)
                        } else {
                            dot.border_1().border_color(cx.theme().colors().icon_muted)
                        }
                    });
                div()
                    .child(
                        ListItem::new(("server", ix))
                            .inset(true)
                            .spacing(ui::ListItemSpacing::Sparse)
                            .toggle_state(ix == self.selected_server)
                            .start_slot(Icon::new(icon).size(IconSize::Small).color(Color::Muted))
                            .child(
                                h_flex()
                                    .gap_2()
                                    .min_w_0()
                                    .flex_1()
                                    .child(Label::new(entry.display_host().to_string()).truncate())
                                    .child(div().flex_1())
                                    .child(status_dot),
                            )
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.pane_focus = PaneFocus::Projects;
                                this.select_server(ix, window, cx);
                            })),
                    )
            })
            .collect::<Vec<_>>();

        let pane = v_flex()
            .w(rems(11.5))
            .flex_none()
            .h_full()
            .py_1()
            .border_r_1()
            .border_color(cx.theme().colors().border_variant)
            .child(
                div()
                    .id("remote-servers")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .children(servers),
            )
            .child(ListSeparator)
            .child(
                ListItem::new("add-server")
                    .inset(true)
                    .spacing(ui::ListItemSpacing::Sparse)
                    .start_slot(Icon::new(IconName::Plus).size(IconSize::Small).color(Color::Muted))
                    .child(Label::new("Add Server"))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.mode = Mode::CreateRemoteServer(CreateRemoteServer::new(window, cx));
                        cx.notify();
                    })),
            )
            .when(has_open_project && is_local, |this| {
                this.child(
                    ListItem::new("add-dev-container")
                        .inset(true)
                        .spacing(ui::ListItemSpacing::Sparse)
                        .start_slot(Icon::new(IconName::Box).size(IconSize::Small).color(Color::Muted))
                        .child(Label::new("Dev Container"))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.init_dev_container_mode(window, cx);
                        })),
                )
            });
        #[cfg(target_os = "windows")]
        let pane = pane.child(
            ListItem::new("add-wsl")
                .inset(true)
                .spacing(ui::ListItemSpacing::Sparse)
                .start_slot(Icon::new(IconName::Linux).size(IconSize::Small).color(Color::Muted))
                .child(Label::new("Add WSL Distro"))
                .on_click(cx.listener(|this, _, window, cx| {
                    this.mode = Mode::AddWslDistro(AddWslDistro::new(window, cx));
                    cx.notify();
                })),
        );
        pane.into_any_element()
    }

    fn render_project_pane(
        &self,
        rows: &[Row],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let rows = if self.state.servers.is_empty() {
            vec![
                v_flex()
                    .size_full()
                    .items_center()
                    .justify_center()
                    .gap_1()
                    .child(Label::new("No servers yet"))
                    .child(
                        Label::new("Add a server on the left to list its folders here.")
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    )
                    .into_any_element(),
            ]
        } else {
            rows.iter()
                .enumerate()
                .map(|(ix, row)| self.render_row(ix, row, window, cx))
                .collect::<Vec<_>>()
        };
        let header = self
            .selected_entry()
            .map(|entry| self.render_pane_header(entry, cx));
        let path_bar = self.render_path_bar(cx);
        v_flex()
            .flex_1()
            .min_w_0()
            .h_full()
            .children(header)
            .children(path_bar)
            .child(
                div()
                    .id("remote-browser-rows")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .track_scroll(&self.list_scroll_handle)
                    .py_1()
                    .children(rows),
            )
            .into_any_element()
    }

    fn render_pane_header(&self, entry: &RemoteEntry, cx: &mut Context<Self>) -> AnyElement {
        let is_ssh = ssh_options(entry).is_some();
        let is_saved_server = matches!(entry, RemoteEntry::Project { .. });
        let this = cx.weak_entity();
        let focus_handle = self.focus_handle(cx);
        let dir_name = self
            .shown_dir(cx)
            .map(|dir| browser::file_name(&dir).to_string())
            .unwrap_or_else(|| "~".to_string());
        let new_menu = PopoverMenu::new("project-new-menu")
            .trigger(
                IconButton::new("project-new", IconName::Plus)
                    .icon_size(IconSize::Small)
                    .tooltip(Tooltip::text("New…")),
            )
            .menu(move |window, cx| {
                {
                    let this = this.clone();
                    let focus_handle = focus_handle.clone();
                    let dir_name = dir_name.clone();
                    Some(ContextMenu::build(window, cx, move |menu, _, _| {
                        menu.context(focus_handle)
                            .action(
                                format!("New Folder in {dir_name}…"),
                                NewFolder.boxed_clone(),
                            )
                            .entry("Open Another Folder…", None, move |window, cx| {
                                this.update(cx, |this, cx| this.open_folder_dialog(window, cx))
                                    .ok();
                            })
                            .separator()
                            .action("Refresh Listing", RefreshListing.boxed_clone())
                    }))
                }
            });

        h_flex()
            .h(rems(2.5))
            .flex_none()
            .px_3()
            .gap_2()
            .border_b_1()
            .border_color(cx.theme().colors().border_variant)
            .child(
                Icon::new(IconName::Server)
                    .size(IconSize::Small)
                    .color(Color::Muted),
            )
            .child(
                Label::new(entry.display_host().to_string())
                    .weight(gpui::FontWeight::SEMIBOLD)
                    .truncate(),
            )
            .child(div().flex_1())
            .when(is_ssh, |this| this.child(new_menu))
            .when(is_saved_server, |this| {
                this.child(
                    IconButton::new("server-options", IconName::Ellipsis)
                        .icon_size(IconSize::Small)
                        .tooltip(Tooltip::text("Server Options"))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.view_selected_server_options(window, cx);
                        })),
                )
            })
            .into_any_element()
    }

    /// The folder shown on the right as clickable parts, with a button that
    /// goes up and one that makes the folder the default.
    fn render_path_bar(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let entry = self.selected_entry()?;
        ssh_options(entry)?;
        let key = server_key(entry);
        let dir = self.shown_dir(cx)?;
        let home = self.home_dir(&key);
        let root = self.resolved_root(entry);
        let typing_path = self.path_query(cx).is_some();
        let browsing_elsewhere = !typing_path
            && self
                .browsers
                .get(&key)
                .is_some_and(|browser| browser.current_dir.is_some());
        let can_make_default = browsing_elsewhere && matches!(entry, RemoteEntry::Project { .. });
        let count = self
            .cache
            .server(&key)
            .and_then(|cache| cache.dirs.get(&dir))
            .map(|cached| cached.folders.len());

        let segments = browser::segments(&dir, home.as_deref());
        let last = segments.len().saturating_sub(1);
        let mut bar = h_flex()
            .h(rems(2.))
            .flex_none()
            .pl_1()
            .pr_2()
            .gap_0p5()
            .border_b_1()
            .border_color(cx.theme().colors().border_variant)
            .child(
                IconButton::new("folder-up", IconName::ChevronLeft)
                    .icon_size(IconSize::Small)
                    .disabled(browser::parent(&dir).is_none())
                    .tooltip(Tooltip::text("Go Up"))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.leave_folder(window, cx);
                    })),
            );
        for (ix, (label, path)) in segments.into_iter().enumerate() {
            if ix > 0 {
                bar = bar.child(Label::new("/").size(LabelSize::Small).color(Color::Disabled));
            }
            let is_default = root.as_deref() == Some(path.as_str());
            let content = h_flex()
                .gap_0p5()
                .when(is_default, |this| {
                    this.child(
                        Icon::new(IconName::Pin)
                            .size(IconSize::XSmall)
                            .color(Color::Accent),
                    )
                })
                .child(if ix == last {
                    Label::new(label)
                        .size(LabelSize::Small)
                        .weight(gpui::FontWeight::SEMIBOLD)
                } else {
                    Label::new(label).size(LabelSize::Small).color(Color::Muted)
                });
            bar = bar.child(if ix == last {
                div().px_1().child(content).into_any_element()
            } else {
                ButtonLike::new(("path-segment", ix))
                    .child(content)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.show_dir(path.clone(), window, cx);
                    }))
                    .into_any_element()
            });
        }
        bar = bar.child(div().flex_1()).children(count.map(|count| {
            Label::new(format!("{count} folder{}", if count == 1 { "" } else { "s" }))
                .size(LabelSize::XSmall)
                .color(Color::Disabled)
        }));
        if can_make_default {
            bar = bar.child(
                Button::new("make-default", "Make Default")
                    .style(ButtonStyle::Outlined)
                    .size(ButtonSize::Compact)
                    .label_size(LabelSize::Small)
                    .start_icon(
                        Icon::new(IconName::Pin)
                            .size(IconSize::XSmall)
                            .color(Color::Accent),
                    )
                    .key_binding(KeyBinding::for_action_in(
                        &MakeDefaultFolder,
                        &self.query_editor.focus_handle(cx),
                        cx,
                    ))
                    .tooltip(Tooltip::text("Open the remote projects window in this folder"))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.make_default_folder(&MakeDefaultFolder, window, cx);
                    })),
            );
        }
        Some(bar.into_any_element())
    }

    fn render_row(
        &self,
        ix: usize,
        row: &Row,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let selected = ix == self.selected_row && self.pane_focus == PaneFocus::Projects;
        match row {
            Row::Section { title, meta } => h_flex()
                .h(rems(1.75))
                .px_3()
                .mt_1()
                .gap_2()
                .child(
                    Label::new(title.clone())
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                )
                .child(div().flex_1())
                .children(meta.clone().map(|meta| {
                    Label::new(meta)
                        .size(LabelSize::XSmall)
                        .color(Color::Disabled)
                }))
                .into_any_element(),
            Row::Entry(entry) => self.render_entry_row(ix, entry, selected, cx),
            Row::ServerHit { server, highlights } => {
                let name = self
                    .state
                    .servers
                    .get(*server)
                    .map(|entry| entry.display_host().to_string())
                    .unwrap_or_default();
                ListItem::new(("server-hit", ix))
                    .inset(true)
                    .spacing(ui::ListItemSpacing::Sparse)
                    .toggle_state(selected)
                    .start_slot(
                        Icon::new(IconName::Server)
                            .size(IconSize::Small)
                            .color(Color::Muted),
                    )
                    .child(HighlightedLabel::new(name, highlights.clone()))
                    .end_slot(
                        Label::new("show projects")
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    )
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.selected_row = ix;
                        this.confirm_default(false, window, cx);
                    }))
                    .into_any_element()
            }
            Row::Connect => ListItem::new(("connect", ix))
                .inset(true)
                .spacing(ui::ListItemSpacing::Sparse)
                .toggle_state(selected)
                .start_slot(
                    Icon::new(IconName::ArrowUpRight)
                        .size(IconSize::Small)
                        .color(Color::Muted),
                )
                .child(Label::new("Connect to list folders"))
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.selected_row = ix;
                    this.connect_selected(window, cx);
                }))
                .into_any_element(),
            Row::Status(text) => h_flex()
                .h(rems(1.875))
                .px_3()
                .gap_2()
                .child(
                    Icon::new(IconName::LoadCircle)
                        .size(IconSize::Small)
                        .color(Color::Muted)
                        .with_rotate_animation(2),
                )
                .child(
                    Label::new(text.clone())
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                )
                .into_any_element(),
            Row::Note(text) => h_flex()
                .h(rems(1.875))
                .px_3()
                .child(
                    Label::new(text.clone())
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                )
                .into_any_element(),
            Row::Error(text) => h_flex()
                .px_3()
                .py_1()
                .gap_2()
                .items_start()
                .child(
                    Icon::new(IconName::Warning)
                        .size(IconSize::Small)
                        .color(Color::Error),
                )
                .child(
                    div().flex_1().min_w_0().child(
                        Label::new(text.clone())
                            .size(LabelSize::Small)
                            .color(Color::Error),
                    ),
                )
                .into_any_element(),
            Row::Prompt(prompt) => {
                // The prompt view fills its container. A question takes the
                // room its lines and input need, such as whether to trust a
                // new host's key, and a status one line.
                div()
                    .px_1()
                    .when(!prompt.read(cx).is_prompting(), |row| row.h(rems(2.25)))
                    .child(prompt.clone())
                    .into_any_element()
            }
            Row::NewFolder(editor) => h_flex()
                .h(rems(1.875))
                .px_3()
                .gap_2()
                .child(
                    Icon::new(IconName::Folder)
                        .size(IconSize::Small)
                        .color(Color::Muted),
                )
                .child(div().flex_1().child(editor.clone()))
                .child(
                    Label::new("Enter creates it")
                        .size(LabelSize::XSmall)
                        .color(Color::Disabled),
                )
                .into_any_element(),
        }
    }

    fn render_entry_row(
        &self,
        ix: usize,
        entry: &EntryRow,
        selected: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let end_label = match (&entry.server_label, entry.open_in, entry.last_opened) {
            (Some(server), _, _) => Some(
                Label::new(server.clone())
                    .size(LabelSize::Small)
                    .color(Color::Muted),
            ),
            (None, OpenMarker::OpenHere, _) => Some(
                Label::new("open here")
                    .size(LabelSize::Small)
                    .color(Color::Accent),
            ),
            (None, OpenMarker::OpenElsewhere, _) => Some(
                Label::new("open")
                    .size(LabelSize::Small)
                    .color(Color::Accent),
            ),
            (None, OpenMarker::Closed, _) if entry.this_folder => Some(
                Label::new("open this folder")
                    .size(LabelSize::Small)
                    .color(Color::Muted),
            ),
            (None, OpenMarker::Closed, Some(when)) => Some(
                Label::new(browser::relative_time(when, Utc::now()))
                    .size(LabelSize::Small)
                    .color(Color::Muted),
            ),
            (None, OpenMarker::Closed, None) => None,
        };
        let is_default = entry.server_label.is_none()
            && entry.server == self.selected_server
            && self
                .selected_entry()
                .and_then(|server| self.resolved_root(server))
                .is_some_and(|root| entry.paths == [root]);
        let enter_button = entry.can_enter.then(|| {
            IconButton::new(("enter", ix), IconName::ChevronRight)
                .icon_size(IconSize::Small)
                .shape(IconButtonShape::Square)
                .tooltip(Tooltip::text("Show Folders Inside"))
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.pane_focus = PaneFocus::Projects;
                    this.selected_row = ix;
                    let rows = this.rows(cx);
                    this.remember_selection(&rows);
                    this.enter_selected_folder(window, cx);
                }))
        });
        let forget_button = entry.saved.filter(|_| !entry.this_folder).map(|_| {
            let server = entry.server;
            let paths = entry.paths.clone();
            IconButton::new(("forget", ix), IconName::Trash)
                .icon_size(IconSize::Small)
                .shape(IconButtonShape::Square)
                .tooltip(Tooltip::text("Remove from Recent"))
                .on_click(cx.listener(move |this, _, _, cx| {
                    if let Some(RemoteEntry::Project { index, .. }) =
                        this.state.servers.get(server)
                    {
                        let index = *index;
                        this.delete_remote_project(
                            index,
                            &RemoteProject {
                                paths: paths.clone(),
                            },
                            cx,
                        );
                    }
                }))
        });
        let unopened_listing =
            entry.saved.is_none() && entry.server_label.is_none() && !entry.this_folder;
        let icon = if entry.this_folder {
            IconName::FolderOpen
        } else {
            IconName::Folder
        };
        let item = ListItem::new(("entry", ix))
            .inset(true)
            .spacing(ui::ListItemSpacing::Sparse)
            .toggle_state(selected)
            .start_slot(Icon::new(icon).size(IconSize::Small).color(Color::Muted))
            .child(
                h_flex()
                    .gap_2()
                    .min_w_0()
                    .flex_1()
                    .child(
                        HighlightedLabel::new(entry.name.clone(), entry.highlights.clone())
                            .when(unopened_listing, |label| label.color(Color::Muted))
                            .map(|label| {
                                if entry.server_label.is_some() {
                                    label.truncate_start()
                                } else {
                                    label.truncate()
                                }
                            }),
                    )
                    .when(!entry.detail.is_empty(), |this| {
                        this.child(
                            Label::new(entry.detail.clone())
                                .size(LabelSize::Small)
                                .color(Color::Muted)
                                .truncate(),
                        )
                    })
                    .child(div().flex_1())
                    .when(is_default, |this| {
                        this.child(
                            h_flex()
                                .flex_none()
                                .gap_0p5()
                                .child(
                                    Icon::new(IconName::Pin)
                                        .size(IconSize::XSmall)
                                        .color(Color::Accent),
                                )
                                .child(
                                    Label::new("default")
                                        .size(LabelSize::Small)
                                        .color(Color::Accent),
                                ),
                        )
                    })
                    .children(end_label.map(|label| div().flex_none().child(label))),
            )
            // One click selects and a second opens, so browsing with the mouse
            // never opens a folder by accident.
            .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                this.pane_focus = PaneFocus::Projects;
                this.selected_row = ix;
                let rows = this.rows(cx);
                this.remember_selection(&rows);
                if event.click_count() >= 2 {
                    this.confirm_default(event.modifiers().secondary(), window, cx);
                } else {
                    cx.notify();
                }
            }));
        let item = match (forget_button, enter_button) {
            (Some(forget), enter) => {
                let hover = h_flex().gap_0p5().child(forget).children(enter);
                let enter_again = entry.can_enter.then(|| {
                    Icon::new(IconName::ChevronRight)
                        .size(IconSize::Small)
                        .color(Color::Muted)
                });
                item.when_some(enter_again, |item, icon| {
                    item.end_slot(div().px_1().child(icon))
                })
                .end_slot_on_hover(hover)
            }
            (None, enter) => item.when_some(enter, |item, enter| item.end_slot(enter)),
        };
        item.into_any_element()
    }

    fn render_default_footer(&self, rows: &[Row], cx: &mut Context<Self>) -> AnyElement {
        let selected = rows.get(self.selected_row);
        let confirm_button = |label: String| {
            Button::new("select", label)
                .key_binding(KeyBinding::for_action(&menu::Confirm, cx))
                .on_click(|_, window, cx| window.dispatch_action(menu::Confirm.boxed_clone(), cx))
        };
        let shorten = |name: &str| {
            if name.chars().count() > 28 {
                format!("{}…", name.chars().take(27).collect::<String>())
            } else {
                name.to_string()
            }
        };
        let mut hint = None;
        let typing_path = self.path_query(cx).is_some();
        let buttons: Vec<AnyElement> = match (self.pane_focus, selected) {
            (PaneFocus::Projects, Some(Row::Entry(entry))) => {
                hint = if typing_path {
                    Some("Tab completes the folder name")
                } else if entry.this_folder {
                    Some("← goes up, double-click opens")
                } else if entry.can_enter {
                    Some("→ shows the folders inside, ← goes up, double-click opens")
                } else {
                    Some("Double-click opens")
                };
                // The other button opens where Enter doesn't.
                let secondary_label = if self.create_new_window {
                    "This Window"
                } else {
                    "New Window"
                };
                vec![
                    Button::new("open_new_window", secondary_label)
                        .key_binding(KeyBinding::for_action(&menu::SecondaryConfirm, cx))
                        .on_click(|_, window, cx| {
                            window.dispatch_action(menu::SecondaryConfirm.boxed_clone(), cx)
                        })
                        .into_any_element(),
                    confirm_button(format!("Open {}", shorten(&entry.name))).into_any_element(),
                ]
            }
            (PaneFocus::Projects, Some(Row::Connect)) => {
                vec![confirm_button("Connect".to_string()).into_any_element()]
            }
            (PaneFocus::Projects, Some(Row::ServerHit { .. })) => {
                vec![confirm_button("Show Projects".to_string()).into_any_element()]
            }
            (PaneFocus::Servers, _) => {
                hint = Some("↑↓ picks a server, Tab or → shows its folders");
                vec![confirm_button("Show Projects".to_string()).into_any_element()]
            }
            _ => Vec::new(),
        };
        // The answer goes in below the question, which has no box around it.
        if rows
            .iter()
            .any(|row| matches!(row, Row::Prompt(prompt) if prompt.read(cx).is_prompting()))
        {
            hint = Some("Type the answer below the question, then press Enter");
        }
        h_flex()
            .w_full()
            .p_1p5()
            .gap_1()
            .border_t_1()
            .border_color(cx.theme().colors().border_variant)
            .children(hint.map(|hint| {
                Label::new(hint)
                    .size(LabelSize::Small)
                    .color(Color::Muted)
                    .ml_1()
            }))
            .child(div().flex_1())
            .children(buttons)
            .into_any_element()
    }
}


fn spawn_ssh_config_watch(fs: Arc<dyn Fs>, cx: &Context<RemoteServerProjects>) -> Task<()> {
    enum ConfigSource {
        User(String),
        Global(String),
    }

    let mut streams = Vec::new();
    let mut tasks = Vec::new();

    // Setup User Watcher
    let user_path = user_ssh_config_file();
    info!("SSH: Watching User Config at: {:?}", user_path);

    // We clone 'fs' here because we might need it again for the global watcher.
    let (user_s, user_t) = watch_config_file(cx.background_executor(), fs.clone(), user_path);
    streams.push(user_s.map(ConfigSource::User).boxed());
    tasks.push(user_t);

    // Setup Global Watcher
    if let Some(gp) = global_ssh_config_file() {
        info!("SSH: Watching Global Config at: {:?}", gp);
        let (global_s, global_t) =
            watch_config_file(cx.background_executor(), fs, gp.to_path_buf());
        streams.push(global_s.map(ConfigSource::Global).boxed());
        tasks.push(global_t);
    } else {
        debug!("SSH: No Global Config defined.");
    }

    // Combine into a single stream so that only one is parsed at once.
    let mut merged_stream = futures::stream::select_all(streams);

    cx.spawn(async move |remote_server_projects, cx| {
        let _tasks = tasks; // Keeps the background watchers alive
        let mut global_hosts = BTreeSet::default();
        let mut user_hosts = BTreeSet::default();

        while let Some(event) = merged_stream.next().await {
            match event {
                ConfigSource::Global(content) => {
                    global_hosts = parse_ssh_config_hosts(&content);
                }
                ConfigSource::User(content) => {
                    user_hosts = parse_ssh_config_hosts(&content);
                }
            }

            // Sync to Model
            if remote_server_projects
                .update(cx, |project, cx| {
                    project.ssh_config_servers = global_hosts
                        .iter()
                        .chain(user_hosts.iter())
                        .map(SharedString::from)
                        .collect();
                    project.refresh_servers(cx);
                })
                .is_err()
            {
                return;
            }
        }
    })
}

fn get_text(element: &Entity<Editor>, cx: &mut App) -> String {
    element.read(cx).text(cx).trim().to_string()
}

impl ModalView for RemoteServerProjects {
    fn on_before_dismiss(
        &mut self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> DismissDecision {
        DismissDecision::Dismiss(self.allow_dismissal)
    }
}

impl Focusable for RemoteServerProjects {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        match &self.mode {
            Mode::Default => self.query_editor.focus_handle(cx),
            Mode::ProjectPicker(picker) => picker.focus_handle(cx),
            _ => self.focus_handle.clone(),
        }
    }
}

impl EventEmitter<DismissEvent> for RemoteServerProjects {}

impl Render for RemoteServerProjects {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.mark_shown_prompt(cx);
        let width = match self.mode {
            Mode::Default => rems(48.),
            _ => rems(34.),
        };
        div()
            .elevation_3(cx)
            .w(width)
            .key_context("RemoteServerModal")
            .on_action(cx.listener(Self::cancel))
            .on_action(cx.listener(Self::confirm))
            .on_action(cx.listener(Self::secondary_confirm))
            .on_action(cx.listener(Self::select_next))
            .on_action(cx.listener(Self::select_previous))
            .on_action(cx.listener(Self::select_child))
            .on_action(cx.listener(Self::select_parent))
            .on_action(cx.listener(Self::toggle_pane))
            .on_action(cx.listener(Self::new_folder))
            .on_action(cx.listener(Self::refresh_listing))
            .on_action(cx.listener(Self::make_default_folder))
            .on_action(cx.listener(Self::delete_or_go_up))
            .capture_any_mouse_down(cx.listener(|this, _, window, cx| {
                this.focus_handle(cx).focus(window, cx);
            }))
            .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                if matches!(this.mode, Mode::Default) {
                    cx.emit(DismissEvent)
                }
            }))
            .child(match &self.mode {
                Mode::Default => self.render_default(window, cx).into_any_element(),
                Mode::ViewServerOptions(state) => self
                    .render_view_options(state.clone(), window, cx)
                    .into_any_element(),
                Mode::ProjectPicker(element) => element.clone().into_any_element(),
                Mode::CreateRemoteServer(state) => self
                    .render_create_remote_server(state, window, cx)
                    .into_any_element(),
                Mode::CreateRemoteDevContainer(state) => self
                    .render_create_dev_container(state, window, cx)
                    .into_any_element(),
                Mode::EditNickname(state) => self
                    .render_edit_nickname(state, window, cx)
                    .into_any_element(),
                #[cfg(target_os = "windows")]
                Mode::AddWslDistro(state) => self
                    .render_add_wsl_distro(state, window, cx)
                    .into_any_element(),
            })
    }
}

#[cfg(test)]
mod filter_tests {
    use super::*;

    fn ssh_config_entry(host: &'static str) -> RemoteEntry {
        RemoteEntry::SshConfig {
            host: SharedString::from(host),
        }
    }

    #[test]
    fn test_filter_sync_repopulates_after_rebuild() {
        let entries = vec![ssh_config_entry("alpha"), ssh_config_entry("beta")];
        let mut state = DefaultState {
            filter_data: Arc::new(FilterData::build(&entries)),
            servers: entries,
            filtered_servers: None,
        };

        state.filter_sync("alp");
        let filtered = state.filtered_servers.as_ref().expect("should filter");
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].server_index, 0);
        assert!(!filtered[0].host_positions.is_empty());

        // The filtered index resolves back into the original server list.
        match &state.servers[filtered[0].server_index] {
            RemoteEntry::SshConfig { host, .. } => assert_eq!(host.as_ref(), "alpha"),
            _ => panic!("expected SshConfig"),
        }

        state.filter_sync("");
        assert!(state.filtered_servers.is_none());
    }
}

#[cfg(test)]
mod create_host_tests {
    use super::*;
    use gpui::TestAppContext;

    fn init_test(cx: &mut TestAppContext) -> Arc<AppState> {
        cx.update(|cx| {
            // Tests running at once would share one database otherwise.
            cx.set_global(db::AppDatabase::test_new());
            let state = AppState::test(cx);
            crate::init(cx);
            editor::init(cx);
            state
        })
    }

    #[gpui::test]
    async fn test_create_host_from_ssh_config_returns_new_connection_index(
        cx: &mut TestAppContext,
    ) {
        let app_state = init_test(cx);
        let fs: Arc<dyn Fs> = app_state.fs.clone();

        cx.update(|cx| {
            update_settings_file(fs.clone(), cx, |settings, _| {
                settings.remote.ssh_connections = Some(vec![SshConnection {
                    host: "host-a.example".to_string(),
                    projects: BTreeSet::from_iter([RemoteProject {
                        paths: vec!["/path/to/project-a".to_string()],
                    }]),
                    ..Default::default()
                }]);
            });
        });
        cx.run_until_parked();

        let project = Project::test(fs.clone(), [], cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project, window, cx));

        let modal = workspace.update_in(cx, |_workspace, window, cx| {
            let weak = cx.weak_entity();
            cx.new(|cx| RemoteServerProjects::new(false, fs.clone(), window, weak, cx))
        });

        let host_b = SharedString::from("host-b.example");
        let new_index = modal.update(cx, |modal, cx| {
            modal.create_host_from_ssh_config(&host_b, cx)
        });
        cx.run_until_parked();

        let connections = cx.update(|_, cx| {
            RemoteSettings::get_global(cx)
                .ssh_connections()
                .collect::<Vec<_>>()
        });

        assert_eq!(connections.len(), 2);
        assert_eq!(connections[0].host, "host-a.example");
        assert_eq!(connections[1].host, "host-b.example");
        assert_eq!(
            connections[new_index.0].host, "host-b.example",
            "returned index should point at the newly created host"
        );

        assert_eq!(connections[0].projects.len(), 1);
        assert!(connections[new_index.0].projects.is_empty());
    }
}

#[cfg(test)]
mod two_pane_tests {
    use super::*;
    use extension::ExtensionHostProxy;
    use fs::FakeFs;
    use gpui::{TestAppContext, VisualTestContext};
    use http_client::BlockedHttpClient;
    use node_runtime::NodeRuntime;
    use remote_server::{HeadlessAppState, HeadlessProject};
    use serde_json::json;
    use util::path;

    fn init_test(cx: &mut TestAppContext) -> Arc<AppState> {
        cx.update(|cx| {
            // Tests running at once would share one database otherwise.
            cx.set_global(db::AppDatabase::test_new());
            let state = AppState::test(cx);
            crate::init(cx);
            editor::init(cx);
            release_channel::init(semver::Version::new(0, 0, 0), cx);
            state
        })
    }

    fn set_servers(fs: Arc<dyn Fs>, cx: &mut TestAppContext) {
        cx.update(|cx| {
            update_settings_file(fs, cx, |settings, _| {
                settings.remote.ssh_connections = Some(vec![
                    SshConnection {
                        host: "devbox".to_string(),
                        projects_root: Some("~/Dev".to_string()),
                        projects: BTreeSet::from_iter([
                            RemoteProject {
                                paths: vec!["/home/me".to_string()],
                            },
                            RemoteProject {
                                paths: vec!["/home/me/Dev/python/PecoFence/./".to_string()],
                            },
                            RemoteProject {
                                paths: vec!["/home/me/Dev/tmp".to_string()],
                            },
                        ]),
                        ..Default::default()
                    },
                    SshConnection {
                        host: "other".to_string(),
                        projects: BTreeSet::from_iter([RemoteProject {
                            paths: vec!["/data/work".to_string()],
                        }]),
                        ..Default::default()
                    },
                ]);
            });
        });
        cx.run_until_parked();
    }

    async fn open_modal(
        fs: Arc<dyn Fs>,
        cx: &mut TestAppContext,
    ) -> (Entity<RemoteServerProjects>, &mut VisualTestContext) {
        let project = Project::test(fs.clone(), [], cx).await;
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::test_new(project, window, cx));
        let modal = workspace.update_in(cx, |workspace, window, cx| {
            let weak = cx.weak_entity();
            workspace.toggle_modal(window, cx, |window, cx| {
                RemoteServerProjects::new(false, fs.clone(), window, weak, cx)
            });
            workspace
                .active_modal::<RemoteServerProjects>(cx)
                .expect("the modal is active")
        });
        cx.run_until_parked();
        (modal, cx)
    }

    fn row_names(modal: &Entity<RemoteServerProjects>, cx: &mut VisualTestContext) -> Vec<String> {
        modal.read_with(cx, |modal, cx| {
            modal
                .rows(cx)
                .iter()
                .map(|row| match row {
                    Row::Section { title, .. } => format!("# {title}"),
                    Row::Entry(entry) if entry.this_folder => format!("[this] {}", entry.name),
                    Row::Entry(entry) if entry.detail.is_empty() => entry.name.to_string(),
                    Row::Entry(entry) => format!("{} ({})", entry.name, entry.detail),
                    Row::ServerHit { .. } => "[server]".to_string(),
                    Row::Connect => "[connect]".to_string(),
                    Row::Status(text) => format!("... {text}"),
                    Row::Note(text) => format!("- {text}"),
                    Row::Error(text) => format!("! {text}"),
                    Row::Prompt(_) => "[prompt]".to_string(),
                    Row::NewFolder(_) => "[new folder]".to_string(),
                })
                .collect()
        })
    }

    fn selected_name(modal: &Entity<RemoteServerProjects>, cx: &mut VisualTestContext) -> String {
        modal.read_with(cx, |modal, cx| match modal.rows(cx).get(modal.selected_row) {
            Some(Row::Entry(entry)) => entry.name.to_string(),
            _ => String::new(),
        })
    }

    fn set_query(modal: &Entity<RemoteServerProjects>, text: &str, cx: &mut VisualTestContext) {
        modal.update_in(cx, |modal, window, cx| {
            modal
                .query_editor
                .update(cx, |editor, cx| editor.set_text(text, window, cx));
        });
        cx.run_until_parked();
    }

    #[gpui::test]
    async fn rows_group_saved_projects_around_the_root(cx: &mut TestAppContext) {
        let app_state = init_test(cx);
        let fs = app_state.fs.clone();
        set_servers(fs.clone(), cx);
        let (modal, cx) = open_modal(fs, cx).await;

        // The `/./` path was rewritten when the modal opened.
        let saved_paths = cx.update(|_, cx| {
            RemoteSettings::get_global(cx)
                .ssh_connections()
                .next()
                .expect("devbox")
                .projects
                .iter()
                .flat_map(|project| project.paths.clone())
                .collect::<Vec<_>>()
        });
        assert!(saved_paths.contains(&"/home/me/Dev/python/PecoFence".to_string()));
        assert!(!saved_paths.iter().any(|path| path.contains("/./")));

        // Until the home directory is known, every saved project is recent and
        // the folder list waits for a connection.
        assert_eq!(
            row_names(&modal, cx),
            vec![
                "# Recent",
                "PecoFence (/home/me/Dev/python/PecoFence)",
                "me (/home/me)",
                "tmp (/home/me/Dev/tmp)",
                "# Folders",
                "[connect]",
            ]
        );

        modal.update(cx, |modal, cx| {
            let cache = modal.cache.server_mut("devbox");
            cache.home = Some("/home/me".to_string());
            cache.dirs.insert(
                "/home/me/Dev".to_string(),
                CachedDir {
                    folders: vec!["aws".to_string(), "python".to_string(), "tmp".to_string()],
                    listed_at: 0,
                },
            );
            cx.notify();
        });
        assert_eq!(
            row_names(&modal, cx),
            vec![
                "# Recent",
                "PecoFence (python/PecoFence)",
                "tmp",
                "# Folders in ~/Dev",
                "aws",
                "python",
                "# Elsewhere on devbox",
                "me (/home/me)",
            ]
        );
    }

    #[gpui::test]
    async fn search_filters_the_shown_folder_before_other_places(cx: &mut TestAppContext) {
        let app_state = init_test(cx);
        let fs = app_state.fs.clone();
        set_servers(fs.clone(), cx);
        let (modal, cx) = open_modal(fs, cx).await;

        // Nothing is listed on devbox yet, so only the other server matches.
        set_query(&modal, "work", cx);
        assert_eq!(
            row_names(&modal, cx),
            vec!["# Saved projects on other servers", "/data/work"]
        );
        let server_label = modal.read_with(cx, |modal, cx| match modal.rows(cx).get(1) {
            Some(Row::Entry(entry)) => entry.server_label.clone(),
            _ => None,
        });
        assert_eq!(server_label.as_deref(), Some("other"));

        modal.update(cx, |modal, cx| {
            let cache = modal.cache.server_mut("devbox");
            cache.home = Some("/home/me".to_string());
            for (dir, folders) in [
                ("/home/me/Dev", vec!["aws", "python", "tmp"]),
                ("/home/me/Dev/python", vec!["PecoFence", "next-grammar", "scratch"]),
            ] {
                cache.dirs.insert(
                    dir.to_string(),
                    CachedDir {
                        folders: folders.into_iter().map(String::from).collect(),
                        listed_at: 0,
                    },
                );
            }
            cx.notify();
        });
        set_query(&modal, "py", cx);
        assert_eq!(row_names(&modal, cx), vec!["# In Dev", "python"]);

        // Folders listed before elsewhere on the server are found too.
        set_query(&modal, "gram", cx);
        assert_eq!(
            row_names(&modal, cx),
            vec![
                "# In Dev",
                "- No folder here matches",
                "# Elsewhere on devbox",
                "next-grammar (~/Dev/python)",
            ]
        );
        assert_eq!(selected_name(&modal, cx), "next-grammar");

        // A host match lists the projects of that server.
        set_query(&modal, "oth", cx);
        assert_eq!(
            row_names(&modal, cx),
            vec![
                "# In Dev",
                "- No folder here matches",
                "# Saved projects on other servers",
                "/data/work",
            ]
        );

        // Escape clears the box before it closes the window.
        modal.update_in(cx, |modal, window, cx| modal.cancel(&menu::Cancel, window, cx));
        cx.run_until_parked();
        assert_eq!(modal.read_with(cx, |modal, cx| modal.query(cx)), "");
        assert_eq!(row_names(&modal, cx).first().map(String::as_str), Some("# Recent"));
    }

    #[gpui::test]
    async fn listing_through_a_connection_fills_the_cache(
        cx: &mut TestAppContext,
        server_cx: &mut TestAppContext,
    ) {
        let app_state = init_test(cx);
        server_cx.update(|cx| release_channel::init(semver::Version::new(0, 0, 0), cx));
        let fs = app_state.fs.clone();
        set_servers(fs.clone(), cx);

        let (opts, server_session, connect_guard) = RemoteClient::fake_server(cx, server_cx);
        let remote_fs = FakeFs::new(server_cx.executor());
        remote_fs
            .insert_tree(
                path!("/home/me/Dev"),
                json!({
                    "aws": {},
                    "python": { "PecoFence": {}, "scratch": {} },
                    ".hidden": {},
                    "notes.txt": "x",
                }),
            )
            .await;
        server_cx.update(HeadlessProject::init);
        let languages = Arc::new(language::LanguageRegistry::new(server_cx.executor()));
        let _headless = server_cx.new(|cx| {
            HeadlessProject::new(
                HeadlessAppState {
                    session: server_session,
                    fs: remote_fs.clone(),
                    http_client: Arc::new(BlockedHttpClient),
                    node_runtime: NodeRuntime::unavailable(),
                    languages,
                    extension_host_proxy: Arc::new(ExtensionHostProxy::new()),
                    startup_time: std::time::Instant::now(),
                },
                false,
                cx,
            )
        });
        drop(connect_guard);
        let client = RemoteClient::connect_mock(opts, cx).await;

        let (modal, cx) = open_modal(fs, cx).await;
        let project = cx.update(|_, cx| {
            Project::remote(
                client.clone(),
                app_state.client.clone(),
                app_state.node_runtime.clone(),
                app_state.user_store.clone(),
                app_state.languages.clone(),
                app_state.fs.clone(),
                true,
                cx,
            )
        });
        modal.update(cx, |modal, cx| {
            modal.cache.server_mut("devbox").home = Some("/home/me".to_string());
            let browser = modal
                .browsers
                .entry("devbox".to_string())
                .or_insert_with(ServerBrowser::new);
            browser.status = ConnectionStatus::Connected { client, project };
            modal.list_shown_dir(cx);
        });
        cx.run_until_parked();

        let folders = modal.read_with(cx, |modal, _| {
            modal
                .cache
                .server("devbox")
                .and_then(|cache| cache.dirs.get("/home/me/Dev"))
                .map(|cached| cached.folders.clone())
        });
        assert_eq!(folders, Some(vec!["aws".to_string(), "python".to_string()]));
        assert_eq!(
            row_names(&modal, cx),
            vec![
                "# Recent",
                "PecoFence (python/PecoFence)",
                "tmp",
                "# Folders in ~/Dev",
                "aws",
                "python",
                "# Elsewhere on devbox",
                "me (/home/me)",
            ]
        );

        modal.update_in(cx, |modal, window, cx| {
            let rows = modal.rows(cx);
            modal.selected_row = rows
                .iter()
                .position(|row| matches!(row, Row::Entry(entry) if entry.name.as_ref() == "python"))
                .expect("python row");
            modal.enter_selected_folder(window, cx);
        });
        cx.run_until_parked();
        assert_eq!(
            row_names(&modal, cx),
            vec!["[this] python", "PecoFence", "scratch"]
        );
        assert_eq!(selected_name(&modal, cx), "python");
        let saved_flags = modal.read_with(cx, |modal, cx| {
            modal
                .rows(cx)
                .iter()
                .filter_map(|row| match row {
                    Row::Entry(entry) => Some(entry.saved.is_some()),
                    _ => None,
                })
                .collect::<Vec<_>>()
        });
        assert_eq!(saved_flags, vec![false, true, false]);

        modal.update_in(cx, |modal, window, cx| {
            assert!(modal.leave_folder(window, cx));
        });
        cx.run_until_parked();
        assert_eq!(selected_name(&modal, cx), "python");

        // Going up from the root shows the folder above it.
        modal.update_in(cx, |modal, window, cx| {
            assert!(modal.leave_folder(window, cx));
        });
        cx.run_until_parked();
        assert_eq!(row_names(&modal, cx), vec!["[this] me", "Dev"]);
        assert_eq!(selected_name(&modal, cx), "Dev");

        // Making home the default clears the setting and shows the start view there.
        modal.update_in(cx, |modal, window, cx| {
            modal.make_default_folder(&MakeDefaultFolder, window, cx)
        });
        cx.run_until_parked();
        let root_setting = cx.update(|_, cx| {
            RemoteSettings::get_global(cx)
                .ssh_connections()
                .next()
                .and_then(|connection| connection.projects_root)
        });
        assert_eq!(root_setting, None);
        assert_eq!(
            row_names(&modal, cx),
            vec![
                "# Recent",
                "PecoFence (Dev/python/PecoFence)",
                "me",
                "tmp (Dev/tmp)",
                "# Folders in ~",
                "Dev",
            ]
        );

        // A typed path lists that folder, filtered by what follows the last slash.
        set_query(&modal, "~/Dev/py", cx);
        assert_eq!(row_names(&modal, cx), vec!["python"]);
        modal.update_in(cx, |modal, window, cx| modal.toggle_pane(&TogglePane, window, cx));
        cx.run_until_parked();
        assert_eq!(modal.read_with(cx, |modal, cx| modal.query(cx)), "~/Dev/python/");
        assert_eq!(
            row_names(&modal, cx),
            vec!["[this] python", "PecoFence", "scratch"]
        );

        set_query(&modal, "/home/me/Dev/", cx);
        assert_eq!(row_names(&modal, cx), vec!["[this] Dev", "aws", "python"]);
        modal.update_in(cx, |modal, window, cx| {
            modal.delete_or_go_up(&DeleteOrGoUp, window, cx)
        });
        cx.run_until_parked();
        assert_eq!(modal.read_with(cx, |modal, cx| modal.query(cx)), "/home/me/Dev");
        assert_eq!(row_names(&modal, cx), vec!["Dev"]);

        // With a typed path, Tab only completes it and stays in this pane.
        set_query(&modal, "/home/me/Dev/", cx);
        modal.update_in(cx, |modal, window, cx| modal.toggle_pane(&TogglePane, window, cx));
        cx.run_until_parked();
        assert!(modal.read_with(cx, |modal, _| modal.pane_focus == PaneFocus::Projects));

        // The Go Up button goes up from the typed path's folder.
        set_query(&modal, "/home/me/Dev/python/", cx);
        modal.update_in(cx, |modal, window, cx| {
            assert!(modal.leave_folder(window, cx));
        });
        cx.run_until_parked();
        assert_eq!(modal.read_with(cx, |modal, cx| modal.query(cx)), "");
        assert_eq!(
            row_names(&modal, cx),
            vec!["[this] Dev", "aws", "python"]
        );
        assert_eq!(selected_name(&modal, cx), "python");

        // A typed folder that can't be listed isn't offered to open.
        set_query(&modal, "/home/me/nope/", cx);
        let rows = row_names(&modal, cx);
        assert!(!rows.contains(&"[this] nope".to_string()), "{rows:?}");
        assert!(rows.iter().any(|row| row.starts_with("! ")), "{rows:?}");
    }
}
