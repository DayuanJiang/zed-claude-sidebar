use gpui::{
    App, Context, EventEmitter, IntoElement, PlatformDisplay, Size, Window,
    WindowBackgroundAppearance, WindowBounds, WindowDecorations, WindowKind, WindowOptions,
    linear_color_stop, linear_gradient, point,
};
use release_channel::ReleaseChannel;
use std::rc::Rc;
use ui::{Render, prelude::*};

pub struct AgentNotification {
    title: SharedString,
    caption: Option<SharedString>,
    icon: IconName,
    project_name: Option<SharedString>,
    view_on_click: bool,
}

impl AgentNotification {
    pub fn new(
        title: impl Into<SharedString>,
        caption: Option<SharedString>,
        icon: IconName,
        project_name: Option<impl Into<SharedString>>,
    ) -> Self {
        Self {
            title: title.into(),
            caption: caption,
            icon,
            project_name: project_name.map(|name| name.into()),
            view_on_click: false,
        }
    }

    /// Clicking anywhere on the pop-up views it, in place of a View button.
    pub fn view_on_click(mut self) -> Self {
        self.view_on_click = true;
        self
    }

    pub fn window_options(screen: Rc<dyn PlatformDisplay>, cx: &App) -> WindowOptions {
        let size = Size {
            width: px(450.),
            height: px(72.),
        };

        let notification_margin_width = px(16.);
        let notification_margin_height = px(-48.);

        let bounds = gpui::Bounds::<Pixels> {
            origin: screen.bounds().top_right()
                - point(
                    size.width + notification_margin_width,
                    notification_margin_height,
                ),
            size,
        };

        let app_id = ReleaseChannel::global(cx).app_id();

        WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            titlebar: None,
            focus: false,
            show: true,
            kind: WindowKind::PopUp,
            is_movable: false,
            display_id: Some(screen.id()),
            window_background: WindowBackgroundAppearance::Transparent,
            app_id: Some(app_id.to_owned()),
            window_min_size: None,
            window_decorations: Some(WindowDecorations::Client),
            tabbing_identifier: None,
            ..Default::default()
        }
    }
}

pub enum AgentNotificationEvent {
    Accepted,
    Dismissed,
}

impl EventEmitter<AgentNotificationEvent> for AgentNotification {}

impl AgentNotification {
    pub fn accept(&mut self, cx: &mut Context<Self>) {
        cx.emit(AgentNotificationEvent::Accepted);
    }

    pub fn dismiss(&mut self, cx: &mut Context<Self>) {
        cx.emit(AgentNotificationEvent::Dismissed);
    }
}

impl Render for AgentNotification {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let ui_font = theme_settings::setup_ui_font(window, cx);
        let line_height = window.line_height();

        let bg = cx.theme().colors().elevated_surface_background;
        let gradient_overflow = || {
            div()
                .h_full()
                .absolute()
                .w_8()
                .bottom_0()
                .right_0()
                .bg(linear_gradient(
                    90.,
                    linear_color_stop(bg, 1.),
                    linear_color_stop(bg.opacity(0.2), 0.),
                ))
        };

        h_flex()
            .id("agent-notification")
            .size_full()
            .p_3()
            .map(|this| {
                if self.view_on_click {
                    this.gap_2()
                } else {
                    this.gap_4()
                }
            })
            .justify_between()
            .elevation_3(cx)
            .text_ui(cx)
            .font(ui_font)
            .border_color(cx.theme().colors().border)
            .rounded_xl()
            .when(self.view_on_click, |this| {
                this.cursor_pointer()
                    .on_click(cx.listener(|this, _event, _, cx| this.accept(cx)))
            })
            .child(
                // The text gives way to the buttons, so a long title can't
                // push them out of the window.
                h_flex()
                    .items_start()
                    .gap_2()
                    .flex_1()
                    .min_w_0()
                    .child(
                        h_flex().h(line_height).justify_center().child(
                            Icon::new(self.icon)
                                .color(Color::Muted)
                                .size(IconSize::Small),
                        ),
                    )
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .max_w(px(300.))
                            .child(
                                div()
                                    .relative()
                                    .text_size(px(14.))
                                    .text_color(cx.theme().colors().text)
                                    .truncate()
                                    .child(self.title.clone())
                                    .child(gradient_overflow()),
                            )
                            .child(
                                h_flex()
                                    .relative()
                                    .min_w_0()
                                    .gap_1p5()
                                    .text_size(px(12.))
                                    .text_color(cx.theme().colors().text_muted)
                                    .truncate()
                                    .when_some(
                                        self.project_name.clone(),
                                        |description, project_name| {
                                            let has_caption = self.caption.is_some();
                                            // The sidebar's pop-ups name the
                                            // SSH host after the folder.
                                            let project = div()
                                                .truncate()
                                                .when(has_caption, |this| {
                                                    if self.view_on_click {
                                                        this.max_w_24()
                                                    } else {
                                                        this.max_w_16()
                                                    }
                                                })
                                                .child(project_name);
                                            let mut row = h_flex().gap_1p5().child(project);
                                            if has_caption {
                                                row = row.child(
                                                    div().size(px(3.)).rounded_full().bg(cx
                                                        .theme()
                                                        .colors()
                                                        .text
                                                        .opacity(0.5)),
                                                );
                                            }
                                            description.child(row)
                                        },
                                    )
                                    .when_some(self.caption.clone(), |description, caption| {
                                        description.child(caption)
                                    })
                                    .child(gradient_overflow()),
                            ),
                    ),
            )
            .map(|this| {
                // A pop-up that opens on click only needs a small close
                // button, which leaves room for the title.
                if self.view_on_click {
                    this.child(
                        IconButton::new("dismiss", IconName::Close)
                            .icon_size(IconSize::Small)
                            .tooltip(ui::Tooltip::text("Dismiss"))
                            .on_click(cx.listener(|this, _event, _, cx| this.dismiss(cx))),
                    )
                } else {
                    this.child(
                        v_flex()
                            .gap_1()
                            .items_center()
                            .child(
                                Button::new("open", "View")
                                    .style(ButtonStyle::Tinted(ui::TintColor::Accent))
                                    .full_width()
                                    .on_click({
                                        cx.listener(move |this, _event, _, cx| {
                                            this.accept(cx);
                                        })
                                    }),
                            )
                            .child(Button::new("dismiss", "Dismiss").full_width().on_click({
                                cx.listener(move |this, _event, _, cx| {
                                    this.dismiss(cx);
                                })
                            })),
                    )
                }
            })
    }
}
