//! A box below the terminal where you write what the program in it gets.
//! Over SSH every key typed into the terminal makes a round trip to the host
//! before it shows, while a box here shows it at once and sends the text in
//! one go. Any terminal can show the plain box ([`ToggleInputBox`]); another
//! crate can put its own view there instead ([`InputArea`]), as the Claude
//! sidebar does for its tabs.

use std::{path::PathBuf, rc::Rc, time::Duration};

use editor::{Editor, EditorMode, MultiBuffer, SizingBehavior};
use gpui::{
    AnyView, App, Bounds, Context, Entity, FocusHandle, Focusable, Keystroke, Pixels, SharedString,
    Window, canvas, div, fill, px, size,
};
use language::{Buffer, language_settings::SoftWrap};
use project::ProjectPath;
use ui::{Tooltip, prelude::*};

use settings::Settings as _;
use terminal::terminal_settings::TerminalSettings;
use theme_settings::ThemeSettings;

use crate::{SendInput, TerminalView, ToggleInputBox, ToggleInputFocus};

/// The plain box grows with its text up to this many lines, then scrolls.
const MAX_INPUT_BOX_LINES: u32 = 10;

/// A view another crate shows below the terminal in place of the plain box.
pub struct InputArea {
    pub view: AnyView,
    pub focus_handle: FocusHandle,
    /// Gets the files dropped on the tab while the area shows, and tells
    /// whether it took them; the terminal gets what it leaves. It runs while
    /// the terminal view is updated.
    pub on_drop: Rc<dyn Fn(DroppedFiles, &mut Window, &mut App) -> bool>,
    /// Gets the text typed or pasted into the terminal while the area
    /// shows, and tells whether it took it; the terminal gets what it
    /// leaves. It runs while the terminal view is updated.
    pub on_text: Option<Rc<dyn Fn(&str, &mut Window, &mut App) -> bool>>,
    /// Hears each key the terminal sends while the area shows, such as an
    /// Escape that stops the program there. It runs while the terminal view
    /// is updated.
    pub on_key: Option<Rc<dyn Fn(&Keystroke, &mut Window, &mut App)>>,
    /// Asked before a key typed into the terminal goes to its program,
    /// while the area shows: whether the area took the key instead. It
    /// runs while the terminal view is updated.
    pub before_key: Option<Rc<dyn Fn(&Keystroke, &mut Window, &mut App) -> bool>>,
    /// Asked when a click or the start of a drag lands on the terminal
    /// while the area shows: whether the keys stay with the area, or come
    /// to it, as a click that only selects text there is no reason to move
    /// them. The terminal gets the keys otherwise. Not asked after Ctrl+G
    /// moved the keys to the terminal.
    pub on_click: Option<Rc<dyn Fn(&mut Window, &mut App) -> bool>>,
}

/// Files dropped on a terminal tab.
pub enum DroppedFiles {
    /// This computer's, as from the Finder.
    Local(Vec<PathBuf>),
    /// The project's, as from its project panel or a file's tab, so on its
    /// host.
    Project(Vec<ProjectPath>),
}

pub(crate) enum InputBox {
    Plain(Entity<Editor>),
    Area { area: InputArea, hidden: bool },
}

/// Rows the terminal has beyond what shows, so a program's last rows can be
/// left out of view without resizing the terminal, which would make the
/// program draw everything again.
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub struct BottomClip {
    pub extra_rows: usize,
    /// How many of the bottom rows not to show, at most `extra_rows`.
    pub hidden_rows: usize,
}

impl TerminalView {
    /// Shows the plain input box below the terminal, see [`ToggleInputBox`].
    pub fn show_input_box(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Entity<Editor>> {
        match &self.input_box {
            Some(InputBox::Plain(editor)) => return Some(editor.clone()),
            Some(InputBox::Area { .. }) => return None,
            None => {}
        }
        let buffer = cx.new(|cx| Buffer::local("", cx));
        let buffer = cx.new(|cx| MultiBuffer::singleton(buffer, cx));
        // Only a full editor with a project gets the project's edit
        // prediction provider, such as Copilot.
        let project = self.project.upgrade();
        let editor = cx.new(|cx| {
            let mut editor = Editor::new(
                EditorMode::Full {
                    scale_ui_elements_with_buffer_font_size: false,
                    show_active_line_background: false,
                    sizing_behavior: SizingBehavior::ExcludeOverscrollMargin,
                },
                buffer,
                project,
                window,
                cx,
            );
            editor.set_show_gutter(false, cx);
            editor.set_show_wrap_guides(false, cx);
            editor.set_show_indent_guides(false, cx);
            editor.set_soft_wrap_mode(SoftWrap::EditorWidth, cx);
            editor.set_use_autoclose(false);
            editor.disable_scrollbars_and_minimap(window, cx);
            // Its buffer belongs to no project; a project on an SSH host
            // would be asked about it.
            editor.disable_lsp_data();
            editor.set_placeholder_text("Enter to send, Shift+Enter for a new line", window, cx);
            editor
        });
        self.input_box = Some(InputBox::Plain(editor.clone()));
        cx.notify();
        Some(editor)
    }

    /// The plain input box, when it shows.
    pub fn input_box(&self) -> Option<&Entity<Editor>> {
        match &self.input_box {
            Some(InputBox::Plain(editor)) => Some(editor),
            _ => None,
        }
    }

    /// Puts `area` below the terminal in place of the plain box, or removes
    /// it. It shows the bottom of the terminal again.
    pub fn set_input_area(&mut self, area: Option<InputArea>, cx: &mut Context<Self>) {
        self.input_box = area.map(|area| InputBox::Area {
            area,
            hidden: false,
        });
        if self.input_box.is_none() {
            self.bottom_clip = BottomClip::default();
            self.raised_rows = 0;
        }
        cx.notify();
    }

    pub fn has_input_area(&self) -> bool {
        matches!(self.input_box, Some(InputBox::Area { .. }))
    }

    pub fn input_area_view(&self) -> Option<&AnyView> {
        match &self.input_box {
            Some(InputBox::Area { area, .. }) => Some(&area.view),
            _ => None,
        }
    }

    /// See [`BottomClip`]. The hidden rows show once you type into the
    /// terminal itself or move there with Ctrl+G, not when a click only
    /// focuses it, such as to select text.
    pub fn set_bottom_clip(&mut self, clip: BottomClip, cx: &mut Context<Self>) {
        let clip = BottomClip {
            extra_rows: clip.extra_rows,
            hidden_rows: clip.hidden_rows.min(clip.extra_rows),
        };
        if self.bottom_clip != clip {
            self.bottom_clip = clip;
            cx.notify();
        }
    }

    pub fn bottom_clip(&self) -> BottomClip {
        self.bottom_clip
    }

    /// Moves what the terminal shows up by `rows`, which go out of view at
    /// its top, for an input area that grows over the terminal's bottom
    /// rows while they must stay in view, as when a program asks something
    /// there. The terminal keeps its size, so the program doesn't draw
    /// everything again.
    pub fn set_raised_rows(&mut self, rows: usize, cx: &mut Context<Self>) {
        if self.raised_rows != rows {
            self.raised_rows = rows;
            cx.notify();
        }
    }

    pub fn raised_rows(&self) -> usize {
        self.raised_rows
    }

    /// Covers what the terminal shows until [`Self::uncover_content`], at
    /// most 3 seconds: a program started by typing its command into a new
    /// shell shows that shell's prompt and the typed lines until it draws.
    pub fn cover_content(&mut self, cx: &mut Context<Self>) {
        self.content_cover = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_secs(3)).await;
            this.update(cx, |this, cx| this.uncover_content(cx)).ok();
        }));
        cx.notify();
    }

    pub fn uncover_content(&mut self, cx: &mut Context<Self>) {
        if self.content_cover.take().is_some() {
            cx.notify();
        }
    }

    pub fn content_covered(&self) -> bool {
        self.content_cover.is_some()
    }

    /// The clip's `extra_rows` when the terminal was last drawn; its size
    /// lacks the rows of a clip set since.
    pub fn sized_with_extra_rows(&self) -> usize {
        self.sized_with_extra_rows
    }

    /// Whether what shows below the terminal took its height when the
    /// terminal was last drawn.
    pub fn sized_with_input(&self) -> bool {
        self.sized_with_input
    }

    /// The focus handle of what shows below the terminal.
    pub fn input_focus_handle(&self, cx: &App) -> Option<FocusHandle> {
        match &self.input_box {
            Some(InputBox::Plain(editor)) => Some(editor.focus_handle(cx)),
            Some(InputBox::Area { area, hidden }) => (!hidden).then(|| area.focus_handle.clone()),
            None => None,
        }
    }

    /// Whether you are typing in the terminal or in what shows below it.
    pub fn contains_focused(&self, window: &Window, cx: &App) -> bool {
        self.focus_handle.contains_focused(window, cx)
            || self
                .input_focus_handle(cx)
                .is_some_and(|focus_handle| focus_handle.contains_focused(window, cx))
    }

    /// The focus handle of the terminal itself, not of what shows below it.
    pub fn terminal_focus_handle(&self) -> FocusHandle {
        self.focus_handle.clone()
    }

    /// Whether the terminal itself has the focus, not what shows below it.
    pub fn terminal_is_focused(&self, window: &Window) -> bool {
        self.focus_handle.is_focused(window)
    }

    /// Focuses what shows below the terminal; false when nothing does.
    pub fn focus_input(&self, window: &mut Window, cx: &mut App) -> bool {
        let Some(focus_handle) = self.input_focus_handle(cx) else {
            return false;
        };
        focus_handle.focus(window, cx);
        true
    }

    pub(crate) fn input_shows(&self) -> bool {
        match &self.input_box {
            Some(InputBox::Plain(_)) => true,
            Some(InputBox::Area { hidden, .. }) => !hidden,
            None => false,
        }
    }

    /// Files dropped on the tab go to the input area while it shows.
    pub(crate) fn drop_into_input_area(
        &self,
        files: DroppedFiles,
        window: &mut Window,
        cx: &mut App,
    ) -> bool {
        let Some(InputBox::Area {
            area,
            hidden: false,
        }) = &self.input_box
        else {
            return false;
        };
        (area.on_drop)(files, window, cx)
    }

    pub(crate) fn toggle_input_box(
        &mut self,
        _: &ToggleInputBox,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let had_focus = self
            .input_focus_handle(cx)
            .is_some_and(|focus_handle| focus_handle.contains_focused(window, cx));
        match &mut self.input_box {
            Some(InputBox::Plain(_)) => self.input_box = None,
            Some(InputBox::Area { hidden, .. }) => *hidden = !*hidden,
            None => {
                self.show_input_box(window, cx);
            }
        }
        if had_focus || !self.focus_input(window, cx) {
            self.focus_handle.focus(window, cx);
        }
        cx.notify();
    }

    /// Moves the focus between the terminal and what shows below it.
    pub(crate) fn toggle_input_focus(
        &mut self,
        _: &ToggleInputFocus,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let input_has_focus = self
            .input_focus_handle(cx)
            .is_some_and(|focus_handle| focus_handle.contains_focused(window, cx));
        if input_has_focus || !self.focus_input(window, cx) {
            self.focus_handle.focus(window, cx);
            self.show_terminal_input(cx);
        }
    }

    /// The key handler of the area below the terminal, see
    /// [`InputArea::on_key`].
    pub(crate) fn input_area_key_handler(
        &self,
    ) -> Option<Rc<dyn Fn(&Keystroke, &mut Window, &mut App)>> {
        match &self.input_box {
            Some(InputBox::Area {
                area,
                hidden: false,
            }) => area.on_key.clone(),
            _ => None,
        }
    }

    /// What the area below the terminal asks before a key goes to the
    /// terminal, see [`InputArea::before_key`].
    pub(crate) fn input_area_before_key(
        &self,
    ) -> Option<Rc<dyn Fn(&Keystroke, &mut Window, &mut App) -> bool>> {
        match &self.input_box {
            Some(InputBox::Area {
                area,
                hidden: false,
            }) => area.before_key.clone(),
            _ => None,
        }
    }

    /// What the area below the terminal asks at a click on the terminal,
    /// with the handle that gets the keys when it says so, see
    /// [`InputArea::on_click`]. None after Ctrl+G moved the keys to the
    /// terminal, as you then use the terminal's own input.
    pub(crate) fn input_area_click_handler(
        &self,
    ) -> Option<(FocusHandle, Rc<dyn Fn(&mut Window, &mut App) -> bool>)> {
        if self.using_terminal_input {
            return None;
        }
        match &self.input_box {
            Some(InputBox::Area {
                area,
                hidden: false,
            }) => Some((area.focus_handle.clone(), area.on_click.clone()?)),
            _ => None,
        }
    }

    /// The text handler of the area below the terminal, see
    /// [`InputArea::on_text`]. None after Ctrl+G moved the keys to the
    /// terminal, as you then use the terminal's own input.
    pub(crate) fn input_area_text_handler(
        &self,
    ) -> Option<Rc<dyn Fn(&str, &mut Window, &mut App) -> bool>> {
        if self.using_terminal_input {
            return None;
        }
        match &self.input_box {
            Some(InputBox::Area {
                area,
                hidden: false,
            }) => area.on_text.clone(),
            _ => None,
        }
    }

    /// The terminal's hidden rows show, as you type into the terminal itself,
    /// and once its task ended, so the line saying why is in view.
    pub fn shows_hidden_rows(&self, window: &Window, cx: &App) -> bool {
        (self.using_terminal_input && self.focus_handle.is_focused(window))
            || self
                .terminal
                .read(cx)
                .task()
                .is_some_and(|task| task.status != terminal::TaskStatus::Running)
    }

    /// A key goes to the terminal: its hidden rows show, as there is what
    /// you type. Under an area of another crate that shows, such as the
    /// Claude sidebar's box, which takes the text typed there itself, they
    /// stay hidden for keys such as Backspace; text and pastes the area
    /// leaves show them (`show_terminal_input`).
    pub(crate) fn use_terminal_input(&mut self, cx: &mut Context<Self>) {
        if matches!(self.input_box, Some(InputBox::Area { hidden: false, .. })) {
            return;
        }
        self.show_terminal_input(cx);
    }

    /// Shows the hidden rows while the terminal has the keys, as after
    /// Ctrl+G moved them there or text went into it.
    pub(crate) fn show_terminal_input(&mut self, cx: &mut Context<Self>) {
        if !self.using_terminal_input {
            self.using_terminal_input = true;
            if self.bottom_clip.hidden_rows > 0 {
                cx.notify();
            }
        }
    }

    pub(crate) fn send_input(
        &mut self,
        _: &SendInput,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(InputBox::Plain(editor)) = &self.input_box else {
            return;
        };
        if self.read_only {
            return;
        }
        let editor = editor.clone();
        let text = editor.read(cx).text(cx);
        editor.update(cx, |editor, cx| editor.clear(window, cx));
        self.terminal.update(cx, |terminal, _| {
            // With nothing typed, Enter still reaches the program, such as
            // to confirm a choice it offers.
            if !text.is_empty() {
                terminal.paste(&text);
            }
            terminal.input(b"\r".as_slice());
        });
    }

    /// The bottom rows out of view this frame.
    pub fn hidden_rows_now(&self, window: &Window, cx: &App) -> usize {
        if self.bottom_clip.extra_rows == 0
            || self.shows_hidden_rows(window, cx)
            || !self.input_shows()
        {
            0
        } else {
            self.bottom_clip.hidden_rows
        }
    }

    /// The offsets of the terminal's element inside its container: how far
    /// its top sits above the container's, and its bottom below.
    pub(crate) fn clip_offsets(&self, window: &Window, cx: &App) -> Option<(Pixels, Pixels)> {
        let clip = self.bottom_clip;
        // The element moves up by the raised rows and keeps its height, while
        // the area they make room for shows.
        let raised_rows = if self.input_shows() { self.raised_rows } else { 0 };
        let raised = self.row_height(cx) * raised_rows as f32;
        if clip.extra_rows == 0 {
            return (raised_rows > 0).then_some((raised, -raised));
        }
        let hidden = self.hidden_rows_now(window, cx);
        // The rows fill the element from its top; what is left of its height
        // below them is less than a row, and goes out of view with them.
        let bounds = self.terminal.read(cx).last_content.terminal_bounds;
        let line_height = self.row_height(cx);
        let leftover = (bounds.height() - line_height * bounds.num_lines() as f32).max(px(0.));
        // GPUI rounds each offset to device pixels. With the one below on a
        // device pixel already, the two add up to the same height whatever
        // the leftover; otherwise the sum can differ by a pixel between two
        // row counts, and the terminal goes back and forth between them.
        let scale = window.scale_factor();
        let below = px(((line_height * hidden as f32 + leftover).as_f32() * scale).round() / scale);
        // The rows shown above the input take their height from the
        // container; the element keeps its own, and so its row count.
        let above =
            line_height * clip.extra_rows as f32 - below + self.rows_above_input_height(window, cx);
        Some((above + raised, below - raised))
    }

    /// The height of a row: the terminal's as Zed last drew it, or what its
    /// font gives while Zed hasn't drawn it. Until then the terminal's
    /// bounds are a stand-in with rows of 5 px, and a clip worked out from
    /// them gave the first frame fewer rows than the next one: a program
    /// that started in between got both sizes (a session's tab had 44 rows,
    /// then 48, in 2 of 15 restarts once its attach script started sooner,
    /// 2026-11-13).
    fn row_height(&self, cx: &App) -> Pixels {
        match self.terminal.read(cx).drawn_size() {
            Some(bounds) => bounds.line_height,
            None => crate::terminal_element::standalone_line_height(cx),
        }
    }

    /// Covers the part of a row that the top edge of the clipped terminal
    /// cuts. The terminal's rows keep to its bottom edge while it is
    /// clipped, and the hidden rows start on a row's edge, so the rest of
    /// its height, less than a row, is at the top.
    pub(crate) fn render_cut_row_cover(&self, cx: &App) -> impl IntoElement {
        let line_height = self.row_height(cx);
        let background = cx.theme().colors().terminal_background;
        canvas(
            |_, _, _| {},
            move |bounds, _, window, _| {
                if line_height <= px(0.) {
                    return;
                }
                // Rounded up to a device pixel, so no edge of the cut row
                // shows under it.
                let cut = bounds.size.height.as_f32().rem_euclid(line_height.as_f32());
                let scale = window.scale_factor();
                let cut = px((cut * scale).ceil() / scale);
                window.paint_quad(fill(
                    Bounds::new(bounds.origin, size(bounds.size.width, cut)),
                    background,
                ));
            },
        )
        .absolute()
        .size_full()
    }

    /// Rows of the program's screen to show right above the input area, such
    /// as Claude's list of background tasks, which sits under rows the clip
    /// hides. The terminal keeps its size: the rows it gives up to them go
    /// out of view at its top.
    pub fn set_rows_above_input(&mut self, rows: Vec<SharedString>, cx: &mut Context<Self>) {
        if self.rows_above_input != rows {
            self.rows_above_input = rows;
            cx.notify();
        }
    }

    pub fn rows_above_input(&self) -> &[SharedString] {
        &self.rows_above_input
    }

    fn shown_rows_above_input(&self, window: &Window, cx: &App) -> &[SharedString] {
        let shown = matches!(self.input_box, Some(InputBox::Area { hidden: false, .. }))
            && self.bottom_clip.extra_rows > 0
            && !self.shows_hidden_rows(window, cx);
        if shown { &self.rows_above_input } else { &[] }
    }

    /// On device pixels, as GPUI lays them out.
    fn rows_above_input_height(&self, window: &Window, cx: &App) -> Pixels {
        let rows = self.shown_rows_above_input(window, cx).len();
        let line_height = self.row_height(cx);
        let scale = window.scale_factor();
        px(((line_height * rows as f32).as_f32() * scale).round() / scale)
    }

    fn render_rows_above_input(&self, window: &Window, cx: &App) -> Option<impl IntoElement> {
        let height = self.rows_above_input_height(window, cx);
        if height <= px(0.) {
            return None;
        }
        let bounds = self.terminal.read(cx).last_content.terminal_bounds;
        let line_height = self.row_height(cx);
        let terminal_settings = TerminalSettings::get_global(cx);
        let theme_settings = ThemeSettings::get_global(cx);
        let font_family = terminal_settings.font_family.as_ref().map_or_else(
            || theme_settings.buffer_font.family.clone(),
            |font_family| font_family.0.clone().into(),
        );
        let font_size = terminal_settings
            .font_size
            .map_or(theme_settings.buffer_font_size(cx), |size| {
                theme_settings::adjusted_font_size(size, cx)
            });
        Some(
            v_flex()
                .w_full()
                .h(height)
                .overflow_hidden()
                // The terminal's text starts a cell in.
                .pl(bounds.cell_width)
                .bg(cx.theme().colors().terminal_background)
                .font_family(font_family)
                .text_size(font_size)
                .line_height(line_height)
                .text_color(cx.theme().colors().text_muted)
                .children(self.shown_rows_above_input(window, cx).iter().map(|row| {
                    div()
                        .h(line_height)
                        .whitespace_nowrap()
                        .overflow_hidden()
                        .child(row.clone())
                })),
        )
    }

    pub(crate) fn render_input(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        match &self.input_box {
            Some(InputBox::Plain(editor)) => {
                Some(self.render_plain_input_box(editor.clone(), window, cx).into_any_element())
            }
            Some(InputBox::Area {
                area,
                hidden: false,
            }) => Some(
                v_flex()
                    .w_full()
                    .flex_none()
                    .children(self.render_rows_above_input(window, cx))
                    .child(area.view.clone())
                    .into_any_element(),
            ),
            _ => None,
        }
    }

    fn render_plain_input_box(
        &self,
        editor: Entity<Editor>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let (line_height, lines) = editor.update(cx, |editor, cx| {
            let line_height = editor
                .style(cx)
                .text
                .line_height_in_pixels(window.rem_size());
            (line_height, editor.max_point(cx).row().0 + 1)
        });
        let lines = lines.clamp(1, MAX_INPUT_BOX_LINES);
        div()
            .key_context("TerminalInputBox")
            .on_action(cx.listener(Self::send_input))
            .w_full()
            .flex_none()
            .p_2()
            .bg(cx.theme().colors().editor_background)
            .child(
                h_flex()
                    .items_end()
                    .gap_2()
                    .pl_2()
                    .pr_1()
                    .py_1()
                    .rounded_md()
                    .border_1()
                    .border_color(cx.theme().colors().border_focused)
                    .child(div().flex_1().h(line_height * lines as f32).child(editor))
                    .child(
                        IconButton::new("send-input", IconName::Send)
                            .style(ButtonStyle::Filled)
                            .tooltip(Tooltip::text("Send"))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.send_input(&SendInput, window, cx)
                            })),
                    ),
            )
    }
}
