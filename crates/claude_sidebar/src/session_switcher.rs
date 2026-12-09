//! The Ctrl-Tab switcher: the Claude sessions you looked at last, newest
//! first. A tap goes back to the previous session; holding Ctrl shows the
//! list, and letting go of it opens the selected row. Modeled on the threads
//! sidebar's switcher in `crates/sidebar/src/thread_switcher.rs`.

use claude_sessions::ClaudeSession;
use gpui::{
    DismissEvent, EventEmitter, FocusHandle, Focusable, Modifiers, ModifiersChangedEvent,
    ScrollHandle, WeakEntity, prelude::*,
};
use ui::{WithScrollbar, prelude::*, rems_from_px};
use util::ResultExt as _;
use workspace::ModalView;

use crate::{
    Badge, ClaudeSidebar, ToggleSessionSwitcher, ToggleSessionSwitcherBack, display_title,
    render_badge,
};

pub(crate) struct SwitcherRow {
    pub session: ClaudeSession,
    pub badge: Badge,
    /// The project, and the host for an SSH session.
    pub place: SharedString,
    /// How long ago the session was last active.
    pub age: SharedString,
}

pub(crate) struct SessionSwitcher {
    sidebar: WeakEntity<ClaudeSidebar>,
    focus_handle: FocusHandle,
    rows: Vec<SwitcherRow>,
    selected: usize,
    /// The modifiers held when the switcher opened; letting go of them opens
    /// the selected row.
    held: Option<Modifiers>,
    scroll_handle: ScrollHandle,
}

impl SessionSwitcher {
    pub fn new(
        sidebar: WeakEntity<ClaudeSidebar>,
        rows: Vec<SwitcherRow>,
        current: Option<String>,
        back: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let held = window.modifiers().modified().then_some(window.modifiers());
        // It starts on the session you looked at before the one you look at,
        // which comes first when you look at one.
        let first_other =
            rows.first()
                .is_some_and(|row| current.as_ref() == Some(&row.session.id)) as usize;
        let selected = if back {
            rows.len().saturating_sub(1)
        } else {
            first_other.min(rows.len().saturating_sub(1))
        };
        let focus_handle = cx.focus_handle();
        cx.on_focus_out(&focus_handle, window, |_, _, _, cx| cx.emit(DismissEvent))
            .detach();
        let scroll_handle = ScrollHandle::new();
        scroll_handle.scroll_to_item(selected);
        Self {
            sidebar,
            focus_handle,
            rows,
            selected,
            held,
            scroll_handle,
        }
    }

    #[cfg(test)]
    pub fn selected_session(&self) -> Option<&str> {
        self.rows
            .get(self.selected)
            .map(|row| row.session.id.as_str())
    }

    fn select(&mut self, ix: usize, cx: &mut Context<Self>) {
        if ix < self.rows.len() && ix != self.selected {
            self.selected = ix;
            self.scroll_handle.scroll_to_item(ix);
            cx.notify();
        }
    }

    fn next(&mut self, _: &ToggleSessionSwitcher, _: &mut Window, cx: &mut Context<Self>) {
        if !self.rows.is_empty() {
            self.select((self.selected + 1) % self.rows.len(), cx);
        }
    }

    fn previous(&mut self, _: &ToggleSessionSwitcherBack, _: &mut Window, cx: &mut Context<Self>) {
        if !self.rows.is_empty() {
            self.select(
                self.selected.checked_sub(1).unwrap_or(self.rows.len() - 1),
                cx,
            );
        }
    }

    /// Opens the selected session the way a click on its sidebar row does,
    /// once the switcher is gone and the focus is back where it was.
    pub fn confirm(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let session = self.rows.get(self.selected).map(|row| row.session.clone());
        cx.emit(DismissEvent);
        let Some(session) = session else {
            return;
        };
        let sidebar = self.sidebar.clone();
        window.defer(cx, move |window, cx| {
            sidebar
                .update(cx, |sidebar, cx| {
                    sidebar.used_session(
                        "open-session-in-switcher",
                        crate::usage::Via::Key,
                        &session.id,
                        cx,
                    );
                    sidebar.open_session(session, window, cx)
                })
                .log_err();
        });
    }

    fn on_confirm(&mut self, _: &menu::Confirm, window: &mut Window, cx: &mut Context<Self>) {
        self.confirm(window, cx);
    }

    fn cancel(&mut self, _: &menu::Cancel, _: &mut Window, cx: &mut Context<Self>) {
        cx.emit(DismissEvent);
    }

    fn modifiers_changed(
        &mut self,
        event: &ModifiersChangedEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(held) = self.held else {
            return;
        };
        if !event.modified() || !held.is_subset_of(event) {
            self.held = None;
            self.confirm(window, cx);
        }
    }
}

impl ModalView for SessionSwitcher {}

impl EventEmitter<DismissEvent> for SessionSwitcher {}

impl Focusable for SessionSwitcher {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for SessionSwitcher {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let selected_bg = cx.theme().colors().element_selected;
        let hover_bg = cx.theme().colors().element_hover;
        v_flex()
            .key_context("ClaudeSessionSwitcher")
            .track_focus(&self.focus_handle)
            .p_1p5()
            .w(rems_from_px(520_f32))
            .elevation_3(cx)
            .on_modifiers_changed(cx.listener(Self::modifiers_changed))
            .on_action(cx.listener(Self::on_confirm))
            .on_action(cx.listener(Self::cancel))
            .on_action(cx.listener(Self::next))
            .on_action(cx.listener(Self::previous))
            .child(
                div().px_1p5().pb_1().child(
                    Label::new("Recent Sessions")
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                ),
            )
            .child(
                v_flex()
                    .id("claude-session-switcher-list")
                    .max_h_128()
                    .overflow_y_scroll()
                    .track_scroll(&self.scroll_handle)
                    .children(self.rows.iter().enumerate().map(|(ix, row)| {
                        h_flex()
                            .id(SharedString::from(format!(
                                "claude-switcher-{}",
                                row.session.id
                            )))
                            .h(px(28.))
                            .px_1p5()
                            .gap_1p5()
                            .rounded_md()
                            .cursor_pointer()
                            .when(ix == self.selected, |row| row.bg(selected_bg))
                            .hover(move |style| style.bg(hover_bg))
                            .active(move |style| style.bg(selected_bg))
                            .child(render_badge(row.badge, true, cx))
                            .child(
                                div().min_w_0().flex_1().child(
                                    Label::new(display_title(&row.session))
                                        .size(LabelSize::Small)
                                        // A stopped session whose tab is
                                        // still open, as in the list.
                                        .color(if row.badge == Badge::None {
                                            Color::Muted
                                        } else {
                                            Color::Default
                                        })
                                        .truncate(),
                                ),
                            )
                            .child(
                                Label::new(row.place.clone())
                                    .size(LabelSize::XSmall)
                                    .color(Color::Muted),
                            )
                            .child(
                                div().w(px(36.)).flex_none().child(
                                    Label::new(row.age.clone())
                                        .size(LabelSize::XSmall)
                                        .color(Color::Muted),
                                ),
                            )
                            .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                                if *hovered {
                                    this.select(ix, cx);
                                }
                            }))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.selected = ix;
                                this.confirm(window, cx);
                            }))
                    })),
            )
            .child(
                div().px_1p5().pt_1().child(
                    Label::new("Hold Ctrl and press Tab to move · let go to open")
                        .size(LabelSize::XSmall)
                        .color(Color::Muted),
                ),
            )
            .vertical_scrollbar_for(&self.scroll_handle, window, cx)
    }
}
