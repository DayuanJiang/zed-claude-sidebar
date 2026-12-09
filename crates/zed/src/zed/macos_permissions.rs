//! Programs run in Zed's terminals, such as `claude`, get Zed's macOS
//! permissions. macOS ties them to the app's signature, so a build signed with
//! another certificate starts without them. At launch this checks the ones
//! those programs need and helps you turn on the missing ones.

use core_foundation::{
    base::TCFType as _,
    boolean::CFBoolean,
    dictionary::{CFDictionary, CFDictionaryRef},
    string::{CFString, CFStringRef},
};
use gpui::{
    DismissEvent, EventEmitter, ExternalDragPayload, FileDragPaths, FocusHandle, Focusable, Image,
    ImageFormat, Render, Subscription, WindowBackgroundAppearance, WindowBounds, WindowDecorations,
    WindowHandle, WindowKind, WindowOptions, img, point, size,
};
use release_channel::ReleaseChannel;
use std::{
    path::PathBuf,
    sync::{
        Arc, LazyLock,
        atomic::{AtomicBool, Ordering},
    },
};
use ui::prelude::*;
use util::ResultExt as _;
use workspace::{ModalView, MultiWorkspace};

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    static kAXTrustedCheckOptionPrompt: CFStringRef;
    fn AXIsProcessTrusted() -> u8;
    fn AXIsProcessTrustedWithOptions(options: CFDictionaryRef) -> u8;
}

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGPreflightScreenCaptureAccess() -> u8;
    fn CGRequestScreenCaptureAccess() -> u8;
}

static CHECKED_THIS_SESSION: AtomicBool = AtomicBool::new(false);

pub fn init(cx: &mut App) {
    cx.observe_new(|_: &mut MultiWorkspace, window, cx| {
        let Some(window) = window else {
            return;
        };
        if CHECKED_THIS_SESSION.swap(true, Ordering::AcqRel) {
            return;
        }
        cx.spawn_in(window, async move |multi_workspace, cx| {
            if Permission::ALL
                .iter()
                .all(|permission| permission.is_granted())
            {
                return;
            }
            multi_workspace
                .update_in(cx, |multi_workspace, window, cx| {
                    multi_workspace.toggle_modal(window, cx, PermissionsModal::new);
                })
                .ok();
        })
        .detach();
    })
    .detach();
}

#[derive(Clone, Copy)]
enum Permission {
    Accessibility,
    ScreenRecording,
    FullDiskAccess,
}

impl Permission {
    const ALL: [Permission; 3] = [
        Permission::Accessibility,
        Permission::ScreenRecording,
        Permission::FullDiskAccess,
    ];

    fn name(self) -> &'static str {
        match self {
            Permission::Accessibility => "Accessibility",
            Permission::ScreenRecording => "Screen Recording",
            Permission::FullDiskAccess => "Full Disk Access",
        }
    }

    fn purpose(self) -> &'static str {
        match self {
            Permission::Accessibility => "Lets programs in the terminal click and type in apps.",
            Permission::ScreenRecording => "Lets programs in the terminal take screenshots.",
            Permission::FullDiskAccess => "Opens any folder or drive without asking.",
        }
    }

    fn settings_url(self) -> &'static str {
        match self {
            Permission::Accessibility => {
                "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility"
            }
            Permission::ScreenRecording => {
                "x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture"
            }
            Permission::FullDiskAccess => {
                "x-apple.systempreferences:com.apple.preference.security?Privacy_AllFiles"
            }
        }
    }

    fn is_granted(self) -> bool {
        match self {
            Permission::Accessibility => unsafe { AXIsProcessTrusted() != 0 },
            Permission::ScreenRecording => unsafe { CGPreflightScreenCaptureAccess() != 0 },
            // macOS has no call that answers this one, but only an app with it
            // can list these folders. The first one that exists decides.
            Permission::FullDiskAccess => {
                let library = paths::home_dir().join("Library");
                ["Mail", "Safari", "Messages"]
                    .into_iter()
                    .find_map(|folder| match std::fs::read_dir(library.join(folder)) {
                        Ok(_) => Some(true),
                        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                            Some(false)
                        }
                        Err(_) => None,
                    })
                    .unwrap_or(true)
            }
        }
    }

    /// Opens the permission's page in System Settings. For the two that macOS
    /// can ask about, it asks first, which adds Zed to the page's list.
    fn request(self, cx: &App) {
        match self {
            Permission::Accessibility => {
                let prompt = unsafe { CFString::wrap_under_get_rule(kAXTrustedCheckOptionPrompt) };
                let options = CFDictionary::from_CFType_pairs(&[(prompt, CFBoolean::true_value())]);
                unsafe { AXIsProcessTrustedWithOptions(options.as_concrete_TypeRef()) };
            }
            Permission::ScreenRecording => {
                unsafe { CGRequestScreenCaptureAccess() };
            }
            Permission::FullDiskAccess => {}
        }
        cx.open_url(self.settings_url());
    }
}

struct PermissionsModal {
    focus_handle: FocusHandle,
    granted: [bool; 3],
    drag_window: Option<WindowHandle<DragZedWindow>>,
    _activation: Subscription,
}

impl PermissionsModal {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        cx.on_release(|this, cx| {
            if let Some(drag_window) = this.drag_window.take() {
                drag_window
                    .update(cx, |_, window, _| window.remove_window())
                    .log_err();
            }
        })
        .detach();
        // You turn them on in System Settings, so look again when you come
        // back to Zed.
        let activation = cx.observe_window_activation(window, |this, window, cx| {
            if window.is_window_active() {
                this.granted = Permission::ALL.map(Permission::is_granted);
                cx.notify();
            }
        });
        Self {
            focus_handle: cx.focus_handle(),
            granted: Permission::ALL.map(Permission::is_granted),
            drag_window: None,
            _activation: activation,
        }
    }

    /// Opens the window with Zed's icon next to System Settings, unless it is
    /// still open.
    fn show_drag_window(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self
            .drag_window
            .is_some_and(|drag_window| drag_window.update(cx, |_, _, _| ()).is_ok())
        {
            return;
        }
        let Some(app_path) = cx.app_path().log_err() else {
            return;
        };
        let Some(screen) = window.display(cx) else {
            return;
        };
        let window_size = size(px(200.), px(170.));
        let screen_bounds = screen.bounds();
        let origin = point(
            screen_bounds.right() - window_size.width - px(24.),
            screen_bounds.center().y - window_size.height / 2.,
        );
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(gpui::Bounds::new(
                origin,
                window_size,
            ))),
            titlebar: None,
            focus: false,
            show: true,
            // Floats over other apps, so System Settings can't cover it.
            kind: WindowKind::PopUp,
            is_movable: false,
            display_id: Some(screen.id()),
            window_background: WindowBackgroundAppearance::Transparent,
            app_id: Some(ReleaseChannel::global(cx).app_id().to_owned()),
            window_decorations: Some(WindowDecorations::Client),
            ..Default::default()
        };
        self.drag_window = cx
            .open_window(options, |_, cx| cx.new(|_| DragZedWindow { app_path }))
            .log_err();
    }
}

impl EventEmitter<DismissEvent> for PermissionsModal {}

impl ModalView for PermissionsModal {
    fn fade_out_background(&self) -> bool {
        true
    }
}

impl Focusable for PermissionsModal {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for PermissionsModal {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.theme().colors();
        let rows = Permission::ALL
            .into_iter()
            .zip(self.granted)
            .enumerate()
            .map(|(ix, (permission, granted))| {
                h_flex()
                    .w_full()
                    .gap_3()
                    .px_4()
                    .py_2()
                    .child(if granted {
                        Icon::new(IconName::Check)
                            .size(IconSize::Small)
                            .color(Color::Success)
                    } else {
                        Icon::new(IconName::Warning)
                            .size(IconSize::Small)
                            .color(Color::Warning)
                    })
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .child(Label::new(permission.name()))
                            .child(
                                Label::new(permission.purpose())
                                    .size(LabelSize::Small)
                                    .color(Color::Muted),
                            ),
                    )
                    .when(!granted, |row| {
                        row.child(
                            Button::new(("open-settings", ix), "Open Settings")
                                .style(ButtonStyle::Filled)
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    permission.request(cx);
                                    this.show_drag_window(window, cx);
                                })),
                        )
                    })
            });

        v_flex()
            .key_context("PermissionsModal")
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(|_, _: &menu::Cancel, _, cx| cx.emit(DismissEvent)))
            .elevation_3(cx)
            .w_96()
            .overflow_hidden()
            .child(
                v_flex()
                    .px_4()
                    .py_3()
                    .gap_1()
                    .border_b_1()
                    .border_color(colors.border_variant)
                    .child(Label::new("Zed Is Missing Permissions"))
                    .child(
                        Label::new(
                            "Programs you run in Zed's terminals, such as claude, use Zed's permissions.",
                        )
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                    ),
            )
            .child(
                v_flex()
                    .py_1()
                    .bg(colors.editor_background)
                    .children(rows),
            )
            .child(
                v_flex()
                    .px_4()
                    .py_3()
                    .gap_2()
                    .border_t_1()
                    .border_color(colors.border_variant)
                    .children(
                        [
                            "In System Settings, drag Zed from the small window into the list and turn it on.",
                            "If Zed is already on there, that entry may belong to another build of Zed: select it, click −, and add Zed again.",
                            "Screen Recording and Full Disk Access take effect after Zed restarts.",
                        ]
                        .map(|hint| Label::new(hint).size(LabelSize::Small).color(Color::Muted)),
                    )
                    .child(
                        h_flex()
                            .justify_end()
                            .gap_2()
                            .child(
                                Button::new("close", "Close")
                                    .on_click(cx.listener(|_, _, _, cx| cx.emit(DismissEvent))),
                            )
                            .child(
                                Button::new("restart", "Restart Zed")
                                    .style(ButtonStyle::Filled)
                                    .on_click(|_, window, cx| {
                                        window.dispatch_action(Box::new(workspace::Reload), cx)
                                    }),
                            ),
                    ),
            )
    }
}

static APP_ICON: LazyLock<Arc<Image>> = LazyLock::new(|| {
    Arc::new(Image::from_bytes(
        ImageFormat::Png,
        include_bytes!("../../resources/app-icon.png").to_vec(),
    ))
});

/// Floats over System Settings with Zed's icon. Dragging the icon out of the
/// window drags the app itself, which is how you add an app to a permission's
/// list without looking for it in Finder.
struct DragZedWindow {
    app_path: PathBuf,
}

struct DraggedZed;

impl Render for DraggedZed {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        img(APP_ICON.clone()).size_12()
    }
}

impl Render for DragZedWindow {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let app_path = self.app_path.clone();
        v_flex()
            .size_full()
            .p_2()
            .items_center()
            .elevation_3(cx)
            .rounded_xl()
            .child(
                h_flex().w_full().justify_end().child(
                    IconButton::new("close", IconName::Close)
                        .icon_size(IconSize::Small)
                        .on_click(|_, window, _| window.remove_window()),
                ),
            )
            .child(
                div()
                    .id("zed-app")
                    .cursor_grab()
                    .child(img(APP_ICON.clone()).size_16())
                    .on_drag(DraggedZed, |_, _, _, cx| cx.new(|_| DraggedZed))
                    .external_drag_payload(move |_: &DraggedZed, _, _| {
                        Some(ExternalDragPayload::Files(FileDragPaths::new([(
                            app_path.clone(),
                            true,
                        )])))
                    }),
            )
            .child(
                Label::new("Drag Zed into the list")
                    .size(LabelSize::Small)
                    .color(Color::Muted),
            )
    }
}
