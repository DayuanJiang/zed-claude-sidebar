use std::{
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::Result;
use askpass::EncryptedPassword;
use auto_update::AutoUpdater;
use futures::{FutureExt as _, channel::oneshot, select};
use gpui::{
    AnyWindowHandle, App, AsyncApp, DismissEvent, Entity, EventEmitter, Focusable, FontFeatures,
    ParentElement as _, Render, SharedString, Task, TextStyleRefinement, WeakEntity,
};
use markdown::{Markdown, MarkdownElement, MarkdownStyle};
use release_channel::ReleaseChannel;
use remote::{ConnectionIdentifier, RemoteClient, RemoteConnectionOptions, RemotePlatform};
use semver::Version;
use settings::Settings;
use theme_settings::ThemeSettings;
use ui::{
    ActiveTheme, CommonAnimationExt, Context, InteractiveElement, KeyBinding, ListItem, Tooltip,
    prelude::*,
};
use ui_input::{ERASED_EDITOR_FACTORY, ErasedEditor};
use workspace::{DismissDecision, ModalView, Workspace};

pub struct RemoteConnectionPrompt {
    connection_string: SharedString,
    nickname: Option<SharedString>,
    is_wsl: bool,
    is_devcontainer: bool,
    status_message: Option<SharedString>,
    prompt: Option<(Entity<Markdown>, oneshot::Sender<EncryptedPassword>)>,
    prompt_cancellation_task: Option<Task<()>>,
    cancellation: Option<oneshot::Sender<()>>,
    editor: Arc<dyn ErasedEditor>,
    is_password_prompt: bool,
    is_masked: bool,
    prompted: bool,
    /// When an answer last went, see `holds_the_keys`.
    answered_at: Option<Instant>,
    /// Keeps the keys in the answer while it is for a running connection,
    /// see `holds_the_keys`.
    focus_guard: Option<gpui::Subscription>,
    /// Whether it joined `AskedPrompts`.
    asked: bool,
    /// The project whose dialog shows the prompt, see `holds_keys_of`.
    shows_on: Option<WeakEntity<Workspace>>,
    /// Draws once more when the time an answer holds the keys ends.
    _answer_hold: Task<()>,
}

/// The prompts the host asked something in, see `prompt_holding_keys`.
#[derive(Default)]
struct AskedPrompts(Vec<WeakEntity<RemoteConnectionPrompt>>);

impl gpui::Global for AskedPrompts {}

/// How long after an answer what you type is still taken for the password
/// again, while Zed connects on: long enough for a host to ask again after a
/// wrong one, short enough that a connection stuck there doesn't hold the
/// keys.
const ANSWER_HOLDS_KEYS: Duration = Duration::from_secs(10);

/// The prompt of a connection shown on `window`'s project in front whose
/// answer is what you type now
/// (`RemoteConnectionPrompt::holds_the_keys`): of Zed's connection dialog, or
/// of another dialog that shows one, as Remote Projects. The first one asked
/// when two do. The Claude sidebar keeps the keys there, as a password typed
/// elsewhere could go to Claude.
pub fn prompt_holding_keys(window: &Window, cx: &App) -> Option<Entity<RemoteConnectionPrompt>> {
    cx.try_global::<AskedPrompts>()?
        .0
        .iter()
        .filter_map(|prompt| prompt.upgrade())
        .find(|prompt| prompt.read(cx).holds_keys_of(window, cx))
}

impl Drop for RemoteConnectionPrompt {
    fn drop(&mut self) {
        if let Some(cancel) = self.cancellation.take() {
            log::debug!("cancelling remote connection");
            cancel.send(()).ok();
        }
    }
}

pub struct RemoteConnectionModal {
    pub prompt: Entity<RemoteConnectionPrompt>,
    paths: Vec<PathBuf>,
    finished: bool,
}

impl RemoteConnectionPrompt {
    pub fn new(
        connection_string: String,
        nickname: Option<String>,
        is_wsl: bool,
        is_devcontainer: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let editor_factory = ERASED_EDITOR_FACTORY
            .get()
            .expect("ErasedEditorFactory to be initialized");
        let editor = (editor_factory)(window, cx);

        Self {
            connection_string: connection_string.into(),
            nickname: nickname.map(|nickname| nickname.into()),
            is_wsl,
            is_devcontainer,
            editor,
            status_message: None,
            cancellation: None,
            prompt: None,
            prompt_cancellation_task: None,
            is_password_prompt: false,
            is_masked: true,
            prompted: false,
            answered_at: None,
            focus_guard: None,
            asked: false,
            shows_on: None,
            _answer_hold: Task::ready(()),
        }
    }

    /// Holds the cancel of the connection this prompt is for. A prompt is
    /// for one connection at a time: Zed shows one connection dialog in a
    /// project, and a second connection that finds it still open would
    /// replace the first one's cancel, which cancels the first, and ask its
    /// password in the first one's dialog; it fails instead.
    pub fn set_cancellation_tx(&mut self, tx: oneshot::Sender<()>) -> Result<()> {
        // Also once the connection is up: its dialog shows until the open
        // that made it is done with it, and dropping this prompt then
        // cancels whatever it holds.
        if self.cancellation.is_some() {
            anyhow::bail!("Zed is still connecting in this window. Try again once it is connected.");
        }
        self.cancellation = Some(tx);
        Ok(())
    }

    /// The connection this prompt is for still runs: what waits on its
    /// cancel is still there.
    pub fn connection_running(&self) -> bool {
        self.cancellation
            .as_ref()
            .is_some_and(|cancellation| !cancellation.is_canceled())
    }

    /// Whether what you type in this window is this prompt's answer: the
    /// host asks now, or Zed connects on within `ANSWER_HOLDS_KEYS` of an
    /// answer, as after a password that may be wrong, when what you type is
    /// the password again. Not once its connection is gone, as a dropped
    /// connection task can leave its question showing.
    pub fn holds_the_keys(&self) -> bool {
        let asking = self
            .prompt
            .as_ref()
            .is_some_and(|(_, answer)| !answer.is_canceled());
        let just_answered = self
            .answered_at
            .is_some_and(|answered| answered.elapsed() < ANSWER_HOLDS_KEYS);
        asking || (just_answered && self.connection_running())
    }

    /// The project whose dialog shows this prompt, said by what made the
    /// dialog. A prompt that doesn't know it holds no keys.
    pub fn show_on(&mut self, workspace: WeakEntity<Workspace>) {
        self.shows_on = Some(workspace);
    }

    /// Its dialog doesn't show it now, as Remote Projects while another
    /// host is selected: it holds no keys until it shows again.
    pub fn hide(&mut self) {
        self.shows_on = None;
    }

    /// Whether the project it shows on is the one in front of `window`;
    /// None when it doesn't know where it shows.
    fn shows_in_front(&self, window: &Window, cx: &App) -> Option<bool> {
        let shows_on = self.shows_on.as_ref()?;
        Some(
            window
                .root::<workspace::MultiWorkspace>()
                .flatten()
                .is_some_and(|multi_workspace| {
                    multi_workspace.read(cx).workspace().downgrade() == *shows_on
                }),
        )
    }

    /// Whether it holds the keys of `window` (`holds_the_keys`): the project
    /// it shows on is the one in front there.
    fn holds_keys_of(&self, window: &Window, cx: &App) -> bool {
        self.holds_the_keys() && self.shows_in_front(window, cx) == Some(true)
    }

    /// The focus of the answer, which the dialog that shows it may track
    /// too, as Zed's connection dialog does also while it connects.
    pub fn answer_focus_handle(&self, cx: &App) -> gpui::FocusHandle {
        self.editor.focus_handle(cx)
    }

    pub fn set_prompt(
        &mut self,
        prompt: String,
        tx: oneshot::Sender<EncryptedPassword>,
        cancellation: oneshot::Receiver<()>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let is_yes_no = prompt.contains("yes/no");
        self.is_password_prompt = !is_yes_no;
        self.is_masked = !is_yes_no;
        self.prompted = true;
        self.editor.set_masked(self.is_masked, window, cx);

        let markdown = cx.new(|cx| Markdown::new_text(prompt.into(), cx));
        self.prompt = Some((markdown, tx));
        self.prompt_cancellation_task = Some(cx.spawn(async move |this, cx| {
            cancellation.await.ok();
            this.update(cx, |this, cx| {
                this.prompt.take();
                cx.notify();
            })
            .ok();
        }));
        self.status_message.take();
        // Not while its project is behind, as you switched projects while
        // Zed connected: the focus guard gives it the keys once you are back.
        if self.shows_in_front(window, cx) != Some(false) {
            window.focus(&self.editor.focus_handle(cx), cx);
        }
        // While it holds the keys, and its dialog is in the project in
        // front, the focus comes back whatever moves it away, as a tab that
        // opens and focuses its box: a password typed there would go to
        // Claude. An input method such as Pinyin takes the keys of a text
        // field before Zed sees them, so the focus has to stay here. The
        // dialog's root tracks this focus also while it says it connects.
        if !self.asked {
            self.asked = true;
            let this = cx.weak_entity();
            let asked = &mut cx.default_global::<AskedPrompts>().0;
            asked.retain(|prompt| prompt.upgrade().is_some());
            asked.push(this);
        }
        if self.focus_guard.is_none() {
            let answer = self.editor.focus_handle(cx);
            self.focus_guard = Some(cx.on_focus_out(&answer, window, |_, _, window, cx| {
                cx.defer_in(window, |this, window, cx| this.take_the_keys_back(window, cx));
            }));
        }
        cx.notify();
    }

    fn take_the_keys_back(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let answer = self.editor.focus_handle(cx);
        if answer.contains_focused(window, cx) || !self.holds_keys_of(window, cx) {
            return;
        }
        // Of two prompts that hold the keys, the one asked first keeps
        // them, as `prompt_holding_keys` says: they don't take turns.
        let this = cx.entity_id();
        let first = cx.try_global::<AskedPrompts>().and_then(|asked| {
            asked
                .0
                .iter()
                .filter_map(|prompt| prompt.upgrade())
                .find(|prompt| {
                    prompt.entity_id() == this || prompt.read(cx).holds_keys_of(window, cx)
                })
        });
        if first.is_none_or(|first| first.entity_id() == this) {
            window.focus(&answer, cx);
        }
    }

    /// Types `text` at the end of the answer, as for a key typed elsewhere
    /// that the Claude sidebar moves here while the host waits for it.
    pub fn type_into_answer(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        let answer = self.editor.text(cx) + text;
        self.editor.set_text(&answer, window, cx);
        self.editor.move_selection_to_end(window, cx);
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn answer(&self, cx: &App) -> String {
        self.editor.text(cx)
    }

    /// True while the host waits for an answer (password, passphrase, yes/no).
    pub fn is_prompting(&self) -> bool {
        self.prompt.is_some()
    }

    /// True once the host asked anything during this connection attempt.
    pub fn prompted(&self) -> bool {
        self.prompted
    }

    pub fn status_message(&self) -> Option<SharedString> {
        self.status_message.clone()
    }

    pub fn is_focused(&self, window: &Window, cx: &App) -> bool {
        self.editor.focus_handle(cx).is_focused(window)
    }

    pub fn set_status(&mut self, status: Option<String>, cx: &mut Context<Self>) {
        self.status_message = status.map(|s| s.into());
        cx.notify();
    }

    pub fn confirm(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some((_, tx)) = self.prompt.take() {
            self.prompt_cancellation_task.take();
            self.status_message = Some("Connecting".into());

            let pw = self.editor.text(cx);
            if let Ok(secure) = EncryptedPassword::try_from(pw.as_ref()) {
                tx.send(secure).ok();
            }
            self.answered_at = Some(Instant::now());
            // A Claude box over the project takes text again then, which
            // it reads as it draws.
            self._answer_hold = cx.spawn(async move |this, cx| {
                cx.background_executor().timer(ANSWER_HOLDS_KEYS).await;
                this.update(cx, |_, cx| cx.notify()).ok();
            });
            self.editor.clear(window, cx);
        }
    }
}

impl Render for RemoteConnectionPrompt {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = ThemeSettings::get_global(cx);

        let mut text_style = window.text_style();
        let refinement = TextStyleRefinement {
            font_family: Some(theme.buffer_font.family.clone()),
            font_features: Some(FontFeatures::disable_ligatures()),
            font_size: Some(theme.buffer_font_size(cx).into()),
            color: Some(cx.theme().colors().editor_foreground),
            background_color: Some(gpui::transparent_black()),
            ..Default::default()
        };

        text_style.refine(&refinement);
        let markdown_style = MarkdownStyle {
            base_text_style: text_style,
            selection_background_color: cx.theme().colors().element_selection_background,
            ..Default::default()
        };

        let is_password_prompt = self.is_password_prompt;
        let is_masked = self.is_masked;
        let (masked_password_icon, masked_password_tooltip) = if is_masked {
            (IconName::Eye, "Toggle to Unmask Password")
        } else {
            (IconName::EyeOff, "Toggle to Mask Password")
        };

        v_flex()
            .key_context("PasswordPrompt")
            .p_2()
            .size_full()

            .when_some(self.prompt.as_ref(), |this, prompt| {
                this.child(
                    v_flex()
                        .text_sm()
                        .size_full()
                        .overflow_hidden()
                        .child(
                            h_flex()
                                .w_full()
                                .justify_between()
                                // Long lines, such as a host key's fingerprint,
                                // wrap rather than run out of view.
                                .child(
                                    div().flex_1().min_w_0().child(MarkdownElement::new(
                                        prompt.0.clone(),
                                        markdown_style,
                                    )),
                                )
                                .when(is_password_prompt, |this| {
                                    this.child(
                                        IconButton::new("toggle_mask", masked_password_icon)
                                            .icon_size(IconSize::Small)
                                            .tooltip(Tooltip::text(masked_password_tooltip))
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.is_masked = !this.is_masked;
                                                this.editor.set_masked(this.is_masked, window, cx);
                                                window.focus(&this.editor.focus_handle(cx), cx);
                                                cx.notify();
                                            })),
                                    )
                                }),
                        )
                        .child(div().flex_1().child(self.editor.render(window, cx))),
                )
                .when(window.capslock().on, |this| {
                    this.child(
                        h_flex()
                            .py_0p5()
                            .min_w_0()
                            .w_full()
                            .gap_1()
                            .child(
                                Icon::new(IconName::Warning)
                                    .size(IconSize::Small)
                                    .color(Color::Muted),
                            )
                            .child(
                                Label::new("Caps lock is on.")
                                    .size(LabelSize::Small)
                                    .color(Color::Muted),
                            ),
                    )
                })
            })
            .when_some(self.status_message.clone(), |this, status_message| {
                this.child(
                    h_flex()
                        .min_w_0()
                        .w_full()
                        .mt_1()
                        .gap_1()
                        .child(
                            Icon::new(IconName::LoadCircle)
                                .size(IconSize::Small)
                                .color(Color::Muted)
                                .with_rotate_animation(2),
                        )
                        .child(
                            Label::new(format!("{}…", status_message))
                                .size(LabelSize::Small)
                                .color(Color::Muted)
                                .truncate()
                                .flex_1(),
                        ),
                )
            })
    }
}

impl RemoteConnectionModal {
    pub fn new(
        connection_options: &RemoteConnectionOptions,
        paths: Vec<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let (connection_string, nickname, is_wsl, is_devcontainer) = match connection_options {
            RemoteConnectionOptions::Ssh(options) => (
                options.connection_string(),
                options.nickname.clone(),
                false,
                false,
            ),
            RemoteConnectionOptions::Wsl(options) => {
                (options.distro_name.clone(), None, true, false)
            }
            RemoteConnectionOptions::Docker(options) => (options.name.clone(), None, false, true),
            #[cfg(feature = "test-support")]
            RemoteConnectionOptions::Mock(options) => {
                (format!("mock-{}", options.id), None, false, false)
            }
        };
        Self {
            prompt: cx.new(|cx| {
                RemoteConnectionPrompt::new(
                    connection_string,
                    nickname,
                    is_wsl,
                    is_devcontainer,
                    window,
                    cx,
                )
            }),
            finished: false,
            paths,
        }
    }

    fn confirm(&mut self, _: &menu::Confirm, window: &mut Window, cx: &mut Context<Self>) {
        self.prompt
            .update(cx, |prompt, cx| prompt.confirm(window, cx))
    }

    pub fn finished(&mut self, cx: &mut Context<Self>) {
        self.finished = true;
        cx.emit(DismissEvent);
    }

    fn dismiss(&mut self, _: &menu::Cancel, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(tx) = self
            .prompt
            .update(cx, |prompt, _cx| prompt.cancellation.take())
        {
            log::debug!("cancelling remote connection");
            tx.send(()).ok();
        }
        self.finished(cx);
    }
}

pub struct SshConnectionHeader {
    pub connection_string: SharedString,
    pub paths: Vec<PathBuf>,
    pub nickname: Option<SharedString>,
    pub is_wsl: bool,
    pub is_devcontainer: bool,
}

impl RenderOnce for SshConnectionHeader {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();

        let mut header_color = theme.colors().text;
        header_color.fade_out(0.96);

        let (main_label, meta_label) = if let Some(nickname) = self.nickname {
            (nickname, Some(format!("({})", self.connection_string)))
        } else {
            (self.connection_string, None)
        };

        let icon = if self.is_wsl {
            IconName::Linux
        } else if self.is_devcontainer {
            IconName::Box
        } else {
            IconName::Server
        };

        h_flex()
            .px(DynamicSpacing::Base12.rems(cx))
            .pt(DynamicSpacing::Base08.rems(cx))
            .pb(DynamicSpacing::Base04.rems(cx))
            .rounded_t_sm()
            .w_full()
            .gap_1p5()
            .child(Icon::new(icon).size(IconSize::Small))
            .child(
                h_flex()
                    .gap_1()
                    .overflow_x_hidden()
                    .child(
                        div()
                            .max_w_96()
                            .overflow_x_hidden()
                            .text_ellipsis()
                            .child(Headline::new(main_label).size(HeadlineSize::XSmall)),
                    )
                    .children(
                        meta_label.map(|label| {
                            Label::new(label).color(Color::Muted).size(LabelSize::Small)
                        }),
                    )
                    .child(div().overflow_x_hidden().text_ellipsis().children(
                        self.paths.into_iter().map(|path| {
                            Label::new(path.to_string_lossy().into_owned())
                                .size(LabelSize::Small)
                                .color(Color::Muted)
                        }),
                    )),
            )
    }
}

impl Render for RemoteConnectionModal {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl ui::IntoElement {
        let nickname = self.prompt.read(cx).nickname.clone();
        let connection_string = self.prompt.read(cx).connection_string.clone();
        let is_wsl = self.prompt.read(cx).is_wsl;
        let is_devcontainer = self.prompt.read(cx).is_devcontainer;

        let theme = cx.theme().clone();
        let body_color = theme.colors().editor_background;

        v_flex()
            .elevation_3(cx)
            .w(rems(34.))
            .border_1()
            .border_color(theme.colors().border)
            .key_context("SshConnectionModal")
            .track_focus(&self.focus_handle(cx))
            .on_action(cx.listener(Self::dismiss))
            .on_action(cx.listener(Self::confirm))
            .child(
                SshConnectionHeader {
                    paths: self.paths.clone(),
                    connection_string,
                    nickname,
                    is_wsl,
                    is_devcontainer,
                }
                .render(window, cx),
            )
            .child(
                div()
                    .w_full()
                    .bg(body_color)
                    .border_y_1()
                    .border_color(theme.colors().border_variant)
                    .child(self.prompt.clone()),
            )
            .child(
                div().w_full().py_1().child(
                    ListItem::new("li-devcontainer-go-back")
                        .inset(true)
                        .spacing(ui::ListItemSpacing::Sparse)
                        .start_slot(Icon::new(IconName::Close).color(Color::Muted))
                        .child(Label::new("Cancel"))
                        .end_slot(
                            KeyBinding::for_action_in(&menu::Cancel, &self.focus_handle(cx), cx)
                                .size(rems_from_px(12_f32)),
                        )
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.dismiss(&menu::Cancel, window, cx);
                        })),
                ),
            )
    }
}

impl Focusable for RemoteConnectionModal {
    fn focus_handle(&self, cx: &gpui::App) -> gpui::FocusHandle {
        self.prompt.read(cx).editor.focus_handle(cx)
    }
}

impl EventEmitter<DismissEvent> for RemoteConnectionModal {}

impl ModalView for RemoteConnectionModal {
    fn on_before_dismiss(
        &mut self,
        _window: &mut Window,
        _: &mut Context<Self>,
    ) -> DismissDecision {
        DismissDecision::Dismiss(self.finished)
    }

    fn fade_out_background(&self) -> bool {
        true
    }
}

#[derive(Clone)]
pub struct RemoteClientDelegate {
    window: AnyWindowHandle,
    ui: WeakEntity<RemoteConnectionPrompt>,
    known_password: Option<EncryptedPassword>,
}

impl RemoteClientDelegate {
    pub fn new(
        window: AnyWindowHandle,
        ui: WeakEntity<RemoteConnectionPrompt>,
        known_password: Option<EncryptedPassword>,
    ) -> Self {
        Self {
            window,
            ui,
            known_password,
        }
    }
}

impl remote::RemoteClientDelegate for RemoteClientDelegate {
    fn ask_password(
        &self,
        prompt: String,
        tx: oneshot::Sender<EncryptedPassword>,
        cancellation: oneshot::Receiver<()>,
        cx: &mut AsyncApp,
    ) {
        let mut known_password = self.known_password.clone();
        if let Some(password) = known_password.take() {
            tx.send(password).ok();
        } else {
            self.window
                .update(cx, |_, window, cx| {
                    self.ui.update(cx, |modal, cx| {
                        modal.set_prompt(prompt, tx, cancellation, window, cx);
                    })
                })
                .ok();
        }
    }

    fn set_status(&self, status: Option<&str>, cx: &mut AsyncApp) {
        self.update_status(status, cx)
    }

    fn download_server_binary_locally(
        &self,
        platform: RemotePlatform,
        release_channel: ReleaseChannel,
        version: Option<Version>,
        cx: &mut AsyncApp,
    ) -> Task<anyhow::Result<PathBuf>> {
        let this = self.clone();
        cx.spawn(async move |cx| {
            AutoUpdater::download_remote_server_release(
                release_channel,
                version.clone(),
                platform.os.as_str(),
                platform.arch.as_str(),
                move |status, cx| this.set_status(Some(status), cx),
                cx,
            )
            .await
            .with_context(|| {
                format!(
                    "Downloading remote server binary (version: {}, os: {}, arch: {})",
                    version
                        .as_ref()
                        .map(|v| format!("{}", v))
                        .unwrap_or("unknown".to_string()),
                    platform.os,
                    platform.arch,
                )
            })
        })
    }

    fn get_download_url(
        &self,
        platform: RemotePlatform,
        release_channel: ReleaseChannel,
        version: Option<Version>,
        cx: &mut AsyncApp,
    ) -> Task<Result<Option<String>>> {
        cx.spawn(async move |cx| {
            AutoUpdater::get_remote_server_release_url(
                release_channel,
                version,
                platform.os.as_str(),
                platform.arch.as_str(),
                cx,
            )
            .await
        })
    }
}

impl RemoteClientDelegate {
    fn update_status(&self, status: Option<&str>, cx: &mut AsyncApp) {
        cx.update(|cx| {
            self.ui
                .update(cx, |modal, cx| {
                    modal.set_status(status.map(|s| s.to_string()), cx);
                })
                .ok()
        });
    }
}

/// Shows a [`RemoteConnectionModal`] on the given workspace and establishes
/// a remote connection. This is a convenience wrapper around
/// [`RemoteConnectionModal`] and [`connect`] suitable for use as the
/// `connect_remote` callback in [`MultiWorkspace::find_or_create_workspace`].
///
/// When the global connection pool already has a live connection for the
/// given options, the modal is skipped entirely and the connection is
/// reused silently.
pub fn connect_with_modal(
    workspace: &Entity<Workspace>,
    connection_options: RemoteConnectionOptions,
    window: &mut Window,
    cx: &mut App,
) -> Task<Result<Option<Entity<RemoteClient>>>> {
    if remote::has_active_connection(&connection_options, cx) {
        return connect_reusing_pool(connection_options, cx);
    }

    workspace.update(cx, |workspace, cx| {
        workspace.toggle_modal(window, cx, |window, cx| {
            RemoteConnectionModal::new(&connection_options, Vec::new(), window, cx)
        });
        let Some(modal) = workspace.active_modal::<RemoteConnectionModal>(cx) else {
            return Task::ready(Err(anyhow::anyhow!(
                "Failed to open remote connection dialog"
            )));
        };
        let prompt = modal.read(cx).prompt.clone();
        let shows_on = cx.weak_entity();
        prompt.update(cx, |prompt, _| prompt.show_on(shows_on));
        connect(
            ConnectionIdentifier::setup(),
            connection_options,
            prompt,
            window,
            cx,
        )
    })
}

/// Dismisses any active [`RemoteConnectionModal`] on the given workspace.
///
/// This should be called after a remote connection attempt completes
/// (success or failure) when the modal was shown on a workspace that may
/// outlive the connection flow — for example, when the modal is shown
/// on a local workspace before switching to a newly-created remote
/// workspace.
pub fn dismiss_connection_modal(workspace: &Entity<Workspace>, cx: &mut gpui::AsyncWindowContext) {
    workspace
        .update_in(cx, |workspace, _window, cx| {
            // Not another connection's dialog that still runs: dropping it
            // would cancel that connection.
            if let Some(modal) = workspace.active_modal::<RemoteConnectionModal>(cx)
                && !modal.read(cx).prompt.read(cx).connection_running()
            {
                modal.update(cx, |modal, cx| modal.finished(cx));
            }
        })
        .ok();
}

/// Creates a [`RemoteClient`] by reusing an existing connection from the
/// global pool. No interactive UI is shown. This should only be called
/// when [`remote::has_active_connection`] returns `true`.
pub fn connect_reusing_pool(
    connection_options: RemoteConnectionOptions,
    cx: &mut App,
) -> Task<Result<Option<Entity<RemoteClient>>>> {
    let delegate: Arc<dyn remote::RemoteClientDelegate> = Arc::new(BackgroundRemoteClientDelegate);

    cx.spawn(async move |cx| {
        let connection = remote::connect(connection_options, delegate.clone(), cx).await?;

        let (_cancel_guard, cancel_rx) = oneshot::channel::<()>();
        cx.update(|cx| {
            RemoteClient::new(
                ConnectionIdentifier::setup(),
                connection,
                cancel_rx,
                delegate,
                cx,
            )
        })
        .await
    })
}

/// Delegate for remote connections that reuse an existing pooled
/// connection. Password prompts are not expected (the SSH transport
/// is already established), but server binary downloads are supported
/// via [`AutoUpdater`].
struct BackgroundRemoteClientDelegate;

impl remote::RemoteClientDelegate for BackgroundRemoteClientDelegate {
    fn ask_password(
        &self,
        prompt: String,
        _tx: oneshot::Sender<EncryptedPassword>,
        _cancellation: oneshot::Receiver<()>,
        _cx: &mut AsyncApp,
    ) {
        log::warn!(
            "Pooled remote connection unexpectedly requires a password \
             (prompt: {prompt})"
        );
    }

    fn set_status(&self, _status: Option<&str>, _cx: &mut AsyncApp) {}

    fn download_server_binary_locally(
        &self,
        platform: RemotePlatform,
        release_channel: ReleaseChannel,
        version: Option<Version>,
        cx: &mut AsyncApp,
    ) -> Task<anyhow::Result<PathBuf>> {
        cx.spawn(async move |cx| {
            AutoUpdater::download_remote_server_release(
                release_channel,
                version.clone(),
                platform.os.as_str(),
                platform.arch.as_str(),
                |_status, _cx| {},
                cx,
            )
            .await
            .with_context(|| {
                format!(
                    "Downloading remote server binary (version: {}, os: {}, arch: {})",
                    version
                        .as_ref()
                        .map(|v| format!("{v}"))
                        .unwrap_or("unknown".to_string()),
                    platform.os,
                    platform.arch,
                )
            })
        })
    }

    fn get_download_url(
        &self,
        platform: RemotePlatform,
        release_channel: ReleaseChannel,
        version: Option<Version>,
        cx: &mut AsyncApp,
    ) -> Task<Result<Option<String>>> {
        cx.spawn(async move |cx| {
            AutoUpdater::get_remote_server_release_url(
                release_channel,
                version,
                platform.os.as_str(),
                platform.arch.as_str(),
                cx,
            )
            .await
        })
    }
}

pub fn connect(
    unique_identifier: ConnectionIdentifier,
    connection_options: RemoteConnectionOptions,
    ui: Entity<RemoteConnectionPrompt>,
    window: &mut Window,
    cx: &mut App,
) -> Task<Result<Option<Entity<RemoteClient>>>> {
    let window = window.window_handle();
    let known_password = match &connection_options {
        RemoteConnectionOptions::Ssh(ssh_connection_options) => ssh_connection_options
            .password
            .as_deref()
            .and_then(|pw| pw.try_into().ok()),
        _ => None,
    };
    let (tx, mut rx) = oneshot::channel();
    if let Err(error) = ui.update(cx, |ui, _cx| ui.set_cancellation_tx(tx)) {
        return Task::ready(Err(error));
    }

    let prompt = ui.downgrade();
    let delegate = Arc::new(RemoteClientDelegate {
        window,
        ui: ui.downgrade(),
        known_password,
    });

    cx.spawn(async move |cx| {
        let client = async {
            let connection = remote::connect(connection_options, delegate.clone(), cx);
            let connection = select! {
                _ = rx => return Ok(None),
                result = connection.fuse() => result,
            }?;
            cx.update(|cx| remote::RemoteClient::new(unique_identifier, connection, rx, delegate, cx))
                .await
        }
        .await;
        // Up, failed or cancelled: its prompt holds no keys any more, which a
        // Claude box reads as it draws.
        prompt.update(cx, |_, cx| cx.notify()).ok();
        client
    })
}

use anyhow::Context as _;

#[cfg(test)]
mod tests {
    use editor::Editor;
    use gpui::TestAppContext;
    use settings::SettingsStore;

    use super::*;

    #[gpui::test]
    fn clears_prompt_when_password_request_is_cancelled(cx: &mut TestAppContext) {
        initialize_test(cx);

        let window = cx.add_window(|window, cx| Editor::single_line(window, cx));
        let prompt = window
            .update(cx, |_, window, cx| {
                cx.new(|cx| {
                    RemoteConnectionPrompt::new(
                        "example.com".to_string(),
                        None,
                        false,
                        false,
                        window,
                        cx,
                    )
                })
            })
            .expect("test window should remain open");

        let (response_sender, _response_receiver) = oneshot::channel();
        let (cancellation_sender, cancellation) = oneshot::channel();
        window
            .update(cx, |_, window, cx| {
                prompt.update(cx, |prompt, cx| {
                    prompt.set_prompt(
                        "Confirm user presence".to_string(),
                        response_sender,
                        cancellation,
                        window,
                        cx,
                    );
                });
            })
            .expect("test window should remain open");

        drop(cancellation_sender);
        cx.run_until_parked();

        assert!(prompt.read_with(cx, |prompt, _| prompt.prompt.is_none()));
    }

    #[gpui::test]
    fn stale_cancellation_does_not_clear_replacement_prompt(cx: &mut TestAppContext) {
        initialize_test(cx);

        let window = cx.add_window(|window, cx| Editor::single_line(window, cx));
        let prompt = window
            .update(cx, |_, window, cx| {
                cx.new(|cx| {
                    RemoteConnectionPrompt::new(
                        "example.com".to_string(),
                        None,
                        false,
                        false,
                        window,
                        cx,
                    )
                })
            })
            .expect("test window should remain open");

        let (first_response_sender, _first_response_receiver) = oneshot::channel();
        let (first_cancellation_sender, first_cancellation) = oneshot::channel();
        let (second_response_sender, _second_response_receiver) = oneshot::channel();
        let (_second_cancellation_sender, second_cancellation) = oneshot::channel();
        window
            .update(cx, |_, window, cx| {
                prompt.update(cx, |prompt, cx| {
                    prompt.set_prompt(
                        "First prompt".to_string(),
                        first_response_sender,
                        first_cancellation,
                        window,
                        cx,
                    );
                    prompt.set_prompt(
                        "Second prompt".to_string(),
                        second_response_sender,
                        second_cancellation,
                        window,
                        cx,
                    );
                });
            })
            .expect("test window should remain open");

        drop(first_cancellation_sender);
        cx.run_until_parked();

        assert!(prompt.read_with(cx, |prompt, _| prompt.prompt.is_some()));
    }

    #[gpui::test]
    fn a_prompt_serves_one_connection(cx: &mut TestAppContext) {
        initialize_test(cx);

        let window = cx.add_window(|window, cx| Editor::single_line(window, cx));
        let prompt = window
            .update(cx, |_, window, cx| {
                cx.new(|cx| {
                    RemoteConnectionPrompt::new(
                        "example.com".to_string(),
                        None,
                        false,
                        false,
                        window,
                        cx,
                    )
                })
            })
            .expect("test window should remain open");

        let (first, first_waits) = oneshot::channel();
        prompt.update(cx, |prompt, _| prompt.set_cancellation_tx(first).unwrap());
        // A second connection that finds this prompt fails and leaves the
        // first one's cancel, which would cancel it once dropped.
        let (second, _second_waits) = oneshot::channel();
        assert!(prompt.update(cx, |prompt, _| prompt.set_cancellation_tx(second).is_err()));
        assert!(prompt.read_with(cx, |prompt, _| prompt.connection_running()));
        // Also once the first connection is up: its dialog shows until its
        // open is done with it.
        drop(first_waits);
        assert!(!prompt.read_with(cx, |prompt, _| prompt.connection_running()));
        let (third, _third_waits) = oneshot::channel();
        assert!(prompt.update(cx, |prompt, _| prompt.set_cancellation_tx(third).is_err()));
    }

    #[gpui::test]
    fn an_answer_holds_the_keys_for_a_while(cx: &mut TestAppContext) {
        initialize_test(cx);

        let window = cx.add_window(|window, cx| Editor::single_line(window, cx));
        let prompt = window
            .update(cx, |_, window, cx| {
                cx.new(|cx| {
                    RemoteConnectionPrompt::new(
                        "example.com".to_string(),
                        None,
                        false,
                        false,
                        window,
                        cx,
                    )
                })
            })
            .expect("test window should remain open");
        let (connection, _connection_waits) = oneshot::channel();
        prompt.update(cx, |prompt, _| prompt.set_cancellation_tx(connection).unwrap());
        let (answer, _answer_waits) = oneshot::channel();
        let (_cancel, cancelled) = oneshot::channel();
        window
            .update(cx, |_, window, cx| {
                prompt.update(cx, |prompt, cx| {
                    prompt.set_prompt("Password:".to_string(), answer, cancelled, window, cx);
                    assert!(prompt.holds_the_keys());
                    prompt.confirm(window, cx);
                })
            })
            .expect("test window should remain open");
        // Zed connects on: what you type is the password again, for a while.
        assert!(prompt.read_with(cx, |prompt, _| prompt.holds_the_keys()));
        prompt.update(cx, |prompt, _| {
            prompt.answered_at = Instant::now().checked_sub(ANSWER_HOLDS_KEYS);
        });
        assert!(!prompt.read_with(cx, |prompt, _| prompt.holds_the_keys()));
    }

    fn initialize_test(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
        });
    }
}
