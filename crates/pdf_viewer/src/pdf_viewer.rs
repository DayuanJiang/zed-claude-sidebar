#[cfg(target_os = "macos")]
mod pdfkit;

#[cfg(not(target_os = "macos"))]
mod pdfkit {
    use anyhow::Result;
    use gpui::{Point, RenderImage, Size};
    use regex::Regex;

    use crate::{Granularity, PageRect, TextSelection};

    pub struct PdfDocument;

    impl PdfDocument {
        pub fn open(_bytes: &[u8]) -> Result<Self> {
            anyhow::bail!("PDF preview is only available on macOS")
        }

        pub fn page_sizes(&self) -> &[Size<f32>] {
            &[]
        }

        pub fn render_page(&self, _index: usize, _scale: f32) -> Result<RenderImage> {
            anyhow::bail!("PDF preview is only available on macOS")
        }

        pub fn select(
            &self,
            _start: (usize, Point<f32>),
            _end: (usize, Point<f32>),
        ) -> Option<TextSelection> {
            None
        }

        pub fn select_at(
            &self,
            _page_index: usize,
            _position: Point<f32>,
            _granularity: Granularity,
        ) -> Option<TextSelection> {
            None
        }

        pub fn select_all(&self) -> Option<TextSelection> {
            None
        }

        pub fn find(&self, _regex: &Regex) -> Vec<Vec<PageRect>> {
            Vec::new()
        }
    }
}

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use anyhow::{Context as _, Result};
use editor::{EditorSettings, EditorSettingsScrollbarProxy};
use file_icons::FileIcons;
use gpui::{
    AnyElement, App, BackgroundExecutor, Bounds, ClipboardItem, Context, CursorStyle,
    DispatchPhase, Entity, EventEmitter, FocusHandle, Focusable, Font, HitboxBehavior, Hsla,
    MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, PinchEvent, Pixels, Point,
    RenderImage, ScrollDelta, ScrollHandle, ScrollWheelEvent, Size, Subscription, Task, WeakEntity,
    Window, actions, canvas, img, point, px, size,
};
use parking_lot::Mutex;
use pdfkit::PdfDocument;
use persistence::PdfViewerDb;
use project::{Project, ProjectEntryId, ProjectPath, search::SearchQuery};
use regex::{Regex, RegexBuilder};
use settings::{SeedQuerySetting, Settings as _};
use theme_settings::ThemeSettings;
use ui::{Scrollbars, Tooltip, WithScrollbar as _, prelude::*};
use util::{ResultExt as _, paths::PathExt as _};
use workspace::{
    ItemId, ItemSettings, Pane, ToolbarItemEvent, ToolbarItemLocation, ToolbarItemView, Workspace,
    WorkspaceId, delete_unloaded_items,
    invalid_item_view::InvalidItemView,
    item::{HighlightedText, Item, ItemHandle, ProjectItem, SerializableItem, TabContentParams},
    searchable::{
        Direction, SearchEvent, SearchOptions, SearchToken, SearchableItem, SearchableItemHandle,
    },
};

actions!(
    pdf_viewer,
    [
        /// Zoom in the PDF.
        ZoomIn,
        /// Zoom out the PDF.
        ZoomOut,
        /// Fit the pages to the width of the view.
        FitWidth,
        /// Show the pages at their actual size.
        ActualSize,
        /// Scroll up a little.
        ScrollUp,
        /// Scroll down a little.
        ScrollDown,
        /// Scroll left a little.
        ScrollLeft,
        /// Scroll right a little.
        ScrollRight,
        /// Scroll up by one screen.
        PageUp,
        /// Scroll down by one screen.
        PageDown,
        /// Scroll to the first page.
        ScrollToTop,
        /// Scroll to the end of the last page.
        ScrollToBottom,
        /// Copy the selected text.
        Copy,
        /// Select all text in the document.
        SelectAll,
    ]
);

const MIN_ZOOM: f32 = 0.1;
const MAX_ZOOM: f32 = 8.0;
const ZOOM_STEP: f32 = 1.2;
const PAGE_GAP: Pixels = px(12.);
const PAGE_MARGIN: Pixels = px(16.);
const SCROLL_STEP: Pixels = px(40.);
const SCROLL_LINE_HEIGHT: f32 = 20.;
// Pages are always drawn on white, whatever the theme, so these follow the
// usual look of a PDF reader. The editor's colors are made for the editor
// background and would hide the page underneath.
const SELECTION_COLOR: Hsla = Hsla {
    h: 0.58,
    s: 0.9,
    l: 0.55,
    a: 0.35,
};
const MATCH_COLOR: Hsla = Hsla {
    h: 0.14,
    s: 1.,
    l: 0.5,
    a: 0.4,
};
const ACTIVE_MATCH_COLOR: Hsla = Hsla {
    h: 0.08,
    s: 1.,
    l: 0.5,
    a: 0.55,
};

/// How long to wait for a file that is still being written, as attempts
/// spaced by [`READ_RETRY_DELAY`]. A download is written a moment after the
/// request reports success; a local file may be mid-way through a recompile.
const DOWNLOAD_READ_ATTEMPTS: usize = 300;
const LOCAL_READ_ATTEMPTS: usize = 20;
const READ_RETRY_DELAY: Duration = Duration::from_millis(100);
/// `%%EOF` ends every PDF, after the cross-reference offset.
const PDF_TRAILER_WINDOW: usize = 1024;

pub fn init(cx: &mut App) {
    workspace::register_project_item::<PdfView>(cx);
    workspace::register_serializable_item::<PdfView>(cx);
}

/// A rectangle on one page, in displayed page points: origin at the top
/// left, rotation applied.
#[derive(Clone, Debug, PartialEq)]
pub struct PageRect {
    pub page: usize,
    pub bounds: Bounds<f32>,
}

pub struct TextSelection {
    pub text: String,
    pub rects: Vec<PageRect>,
}

#[derive(Clone, Copy)]
pub enum Granularity {
    Word,
    Line,
}

#[derive(Clone, Debug)]
pub struct PdfMatch {
    rects: Arc<[PageRect]>,
}

pub struct PdfItem {
    project_path: ProjectPath,
    /// For a remote project this is a path on the host, only ever displayed.
    abs_path: PathBuf,
    entry_id: Option<ProjectEntryId>,
    bytes: Arc<[u8]>,
    reload_task: Task<()>,
    _project_subscription: Subscription,
}

pub enum PdfItemEvent {
    Reloaded,
}

impl EventEmitter<PdfItemEvent> for PdfItem {}

impl PdfItem {
    /// The project path always separates with `/`, while the absolute path of
    /// a file on a Windows host has backslashes, which a Mac doesn't split at.
    fn file_name(&self) -> SharedString {
        self.project_path
            .path
            .file_name()
            .map(|name| SharedString::from(name.to_string()))
            .or_else(|| {
                self.abs_path
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned().into())
            })
            .unwrap_or_else(|| "document.pdf".into())
    }

    /// Reloads the bytes when the file changes on disk, for example after a
    /// LaTeX or Typst recompile, and tells the views to redraw.
    fn reload(&mut self, project: &Entity<Project>, cx: &mut Context<Self>) {
        let load = load_pdf(project, &self.project_path, &self.abs_path, cx);
        self.reload_task = cx.spawn(async move |this, cx| match load.await {
            Ok(bytes) => {
                this.update(cx, |this, cx| {
                    this.bytes = bytes.into();
                    cx.emit(PdfItemEvent::Reloaded);
                })
                .log_err();
            }
            Err(error) => log::warn!("failed to reload PDF: {error:#}"),
        });
    }
}

impl project::ProjectItem for PdfItem {
    fn try_open(
        project: &Entity<Project>,
        path: &ProjectPath,
        cx: &mut App,
    ) -> Option<Task<Result<Entity<Self>>>> {
        let worktree = project.read(cx).worktree_for_id(path.worktree_id, cx)?;
        let worktree = worktree.read(cx);
        // A file opened on its own gets a worktree whose single entry has an
        // empty relative path, so the extension comes from the absolute path.
        let abs_path = worktree.absolutize(&path.path);
        if !abs_path
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("pdf"))
        {
            return None;
        }
        let entry_id = worktree.entry_for_path(&path.path).map(|entry| entry.id);
        let load = load_pdf(project, path, &abs_path, cx);
        let project_path = path.clone();
        let project = project.clone();
        Some(cx.spawn(async move |cx| {
            let bytes = load
                .await
                .with_context(|| format!("Failed to load {}", abs_path.display()))?;
            Ok(cx.new(|cx| {
                let subscription = cx.subscribe(
                    &project,
                    |this: &mut PdfItem, project, event: &project::Event, cx| {
                        if let project::Event::WorktreeUpdatedEntries(worktree_id, entries) = event
                            && *worktree_id == this.project_path.worktree_id
                            && entries
                                .iter()
                                .any(|(path, _, _)| *path == this.project_path.path)
                        {
                            this.reload(&project, cx);
                        }
                    },
                );
                PdfItem {
                    project_path,
                    abs_path,
                    entry_id,
                    bytes: bytes.into(),
                    reload_task: Task::ready(()),
                    _project_subscription: subscription,
                }
            }))
        }))
    }

    fn entry_id(&self, _: &App) -> Option<ProjectEntryId> {
        self.entry_id
    }

    fn project_path(&self, _: &App) -> Option<ProjectPath> {
        Some(self.project_path.clone())
    }

    fn is_dirty(&self) -> bool {
        false
    }
}

fn load_pdf(
    project: &Entity<Project>,
    project_path: &ProjectPath,
    abs_path: &Path,
    cx: &mut App,
) -> Task<Result<Vec<u8>>> {
    let is_local = project
        .read(cx)
        .worktree_for_id(project_path.worktree_id, cx)
        .is_some_and(|worktree| worktree.read(cx).is_local());
    if is_local {
        let fs = project.read(cx).fs().clone();
        let abs_path = abs_path.to_owned();
        let executor = cx.background_executor().clone();
        cx.background_spawn(async move {
            read_complete_pdf(|| fs.load_bytes(&abs_path), LOCAL_READ_ATTEMPTS, &executor).await
        })
    } else {
        download_remote_pdf(project, project_path.clone(), cx)
    }
}

/// A remote worktree cannot read file contents on this side of the
/// connection, so the PDF comes through the same channel as the project
/// panel's "Download..." action, into a scratch file that is removed again.
fn download_remote_pdf(
    project: &Entity<Project>,
    project_path: ProjectPath,
    cx: &mut App,
) -> Task<Result<Vec<u8>>> {
    static NEXT_DOWNLOAD_ID: AtomicU64 = AtomicU64::new(0);

    let directory = download_directory();
    if let Err(error) = std::fs::create_dir_all(&directory) {
        return Task::ready(
            Err(error).with_context(|| format!("Failed to create {}", directory.display())),
        );
    }
    // A Windows host's path doesn't split into a file name here, and would
    // make the name too long.
    let download_id = NEXT_DOWNLOAD_ID.fetch_add(1, Ordering::Relaxed);
    let destination = directory.join(format!("{}-{download_id}.pdf", std::process::id()));
    let download = project.update(cx, |project, cx| {
        project.download_file(
            project_path.worktree_id,
            project_path.path,
            destination.clone(),
            cx,
        )
    });
    let executor = cx.background_executor().clone();
    cx.spawn(async move |cx| {
        let result = match download.await {
            Ok(()) => {
                read_complete_pdf(
                    || {
                        let destination = destination.clone();
                        async move { Ok(std::fs::read(destination)?) }
                    },
                    DOWNLOAD_READ_ATTEMPTS,
                    &executor,
                )
                .await
            }
            Err(error) => Err(error),
        };
        cx.background_spawn(async move {
            if let Err(error) = std::fs::remove_file(&destination)
                && error.kind() != std::io::ErrorKind::NotFound
            {
                log::warn!(
                    "failed to remove downloaded PDF {}: {error}",
                    destination.display()
                );
            }
        })
        .await;
        result
    })
}

fn download_directory() -> PathBuf {
    paths::temp_dir().join("pdf-downloads")
}

/// Reads until the file ends with its `%%EOF` trailer, since a read can
/// catch a writer half way. A file that never gets one is returned as it is
/// and left to PDFKit, which can open some of those too.
async fn read_complete_pdf<F, R>(
    mut read: F,
    attempts: usize,
    executor: &BackgroundExecutor,
) -> Result<Vec<u8>>
where
    F: FnMut() -> R,
    R: Future<Output = Result<Vec<u8>>>,
{
    let mut last_read = None;
    for attempt in 0..attempts {
        if attempt > 0 {
            executor.timer(READ_RETRY_DELAY).await;
        }
        let result = read().await;
        if let Ok(bytes) = &result
            && is_complete_pdf(bytes)
        {
            return result;
        }
        last_read = Some(result);
    }
    last_read.unwrap_or_else(|| Err(anyhow::anyhow!("the PDF was never read")))
}

fn is_complete_pdf(bytes: &[u8]) -> bool {
    let tail = &bytes[bytes.len().saturating_sub(PDF_TRAILER_WINDOW)..];
    bytes.starts_with(b"%PDF-") && tail.windows(5).any(|window| window == b"%%EOF")
}

enum DocumentState {
    Loading,
    Ready {
        /// Used by background tasks: page rendering and search.
        render_document: Arc<Mutex<PdfDocument>>,
        /// A second copy for text selection on the main thread, so dragging
        /// never waits for a page that is being rendered.
        text_document: PdfDocument,
        page_sizes: Arc<[Size<f32>]>,
    },
    Failed(SharedString),
}

#[derive(Clone, Copy, PartialEq)]
enum Zoom {
    FitWidth,
    Fixed(f32),
}

struct PageImage {
    image: Arc<RenderImage>,
    /// Bitmap pixels per PDF point. NaN marks a stale image, kept on screen
    /// until its replacement is ready.
    scale: f32,
}

struct PageLayout {
    top: Pixels,
    size: Size<Pixels>,
}

pub struct PdfView {
    pdf: Entity<PdfItem>,
    project: Entity<Project>,
    focus_handle: FocusHandle,
    document: DocumentState,
    /// Bumped on every reload, so renders of the old document come back stale.
    document_generation: usize,
    zoom: Zoom,
    scroll_handle: ScrollHandle,
    viewport_size: Size<Pixels>,
    /// From the last render, for mouse hit testing and the page indicator.
    layouts: Vec<PageLayout>,
    column_width: Pixels,
    rendered_zoom: f32,
    page_images: HashMap<usize, PageImage>,
    failed_pages: HashSet<usize>,
    render_task: Option<Task<()>>,
    selection: Option<TextSelection>,
    drag_start: Option<(usize, Point<f32>)>,
    search_matches: Vec<PdfMatch>,
    active_match: Option<usize>,
    _load_task: Task<()>,
    _pdf_subscription: Subscription,
}

impl PdfView {
    fn new(
        pdf: Entity<PdfItem>,
        project: Entity<Project>,
        zoom: Zoom,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let pdf_subscription = cx.subscribe(&pdf, |this, _, event, cx| match event {
            PdfItemEvent::Reloaded => this.open_document(cx),
        });
        cx.on_release_in(window, |this, window, _| {
            for (_, page) in this.page_images.drain() {
                window.drop_image(page.image).log_err();
            }
        })
        .detach();

        let mut this = Self {
            pdf,
            project,
            focus_handle: cx.focus_handle(),
            document: DocumentState::Loading,
            document_generation: 0,
            zoom,
            scroll_handle: ScrollHandle::new(),
            viewport_size: Size::default(),
            layouts: Vec::new(),
            column_width: px(0.),
            rendered_zoom: 1.,
            page_images: HashMap::default(),
            failed_pages: HashSet::default(),
            render_task: None,
            selection: None,
            drag_start: None,
            search_matches: Vec::new(),
            active_match: None,
            _load_task: Task::ready(()),
            _pdf_subscription: pdf_subscription,
        };
        this.open_document(cx);
        this
    }

    fn open_document(&mut self, cx: &mut Context<Self>) {
        let bytes = self.pdf.read(cx).bytes.clone();
        let open = cx.background_spawn(async move {
            anyhow::Ok((PdfDocument::open(&bytes)?, PdfDocument::open(&bytes)?))
        });
        self._load_task = cx.spawn(async move |this: WeakEntity<Self>, cx| {
            let result = open.await;
            this.update(cx, |this, cx| {
                let reloaded = matches!(this.document, DocumentState::Ready { .. });
                match result {
                    Ok((render_document, text_document)) => {
                        this.document = DocumentState::Ready {
                            page_sizes: render_document.page_sizes().into(),
                            render_document: Arc::new(Mutex::new(render_document)),
                            text_document,
                        };
                        this.document_generation += 1;
                        for page in this.page_images.values_mut() {
                            page.scale = f32::NAN;
                        }
                        this.failed_pages.clear();
                        this.selection = None;
                        this.drag_start = None;
                        if reloaded {
                            cx.emit(SearchEvent::MatchesInvalidated);
                        }
                    }
                    // A reload that fails keeps the version already on screen.
                    Err(error) if reloaded => log::warn!("failed to reopen PDF: {error:#}"),
                    Err(error) => {
                        this.document = DocumentState::Failed(format!("{error:#}").into())
                    }
                }
                cx.notify();
            })
            .log_err();
        });
    }

    fn page_sizes(&self) -> Option<Arc<[Size<f32>]>> {
        match &self.document {
            DocumentState::Ready { page_sizes, .. } => Some(page_sizes.clone()),
            DocumentState::Loading | DocumentState::Failed(_) => None,
        }
    }

    fn zoom_factor(&self, page_sizes: &[Size<f32>]) -> f32 {
        match self.zoom {
            Zoom::Fixed(zoom) => zoom,
            Zoom::FitWidth => {
                let widest_page = page_sizes
                    .iter()
                    .map(|page_size| page_size.width)
                    .fold(1.0, f32::max);
                let available_width = f32::from(self.viewport_size.width - PAGE_MARGIN * 2.);
                (available_width / widest_page).clamp(MIN_ZOOM, MAX_ZOOM)
            }
        }
    }

    /// Changes the zoom while keeping the content under `anchor` (relative to
    /// the view's top left corner) in place. Without an anchor the top center
    /// of the view stays put, so pages grow evenly to both sides.
    fn set_zoom(&mut self, zoom: Zoom, anchor: Option<Point<Pixels>>, cx: &mut Context<Self>) {
        let Some(page_sizes) = self.page_sizes() else {
            return;
        };
        let old_factor = self.zoom_factor(&page_sizes);
        self.zoom = match zoom {
            Zoom::Fixed(factor) => Zoom::Fixed(factor.clamp(MIN_ZOOM, MAX_ZOOM)),
            Zoom::FitWidth => Zoom::FitWidth,
        };
        let ratio = self.zoom_factor(&page_sizes) / old_factor;
        let anchor = anchor.unwrap_or(point(self.viewport_size.width / 2., px(0.)));
        let offset = self.scroll_handle.offset();
        self.scroll_handle.set_offset(point(
            (offset.x - anchor.x) * ratio + anchor.x,
            (offset.y - anchor.y) * ratio + anchor.y,
        ));
        cx.notify();
    }

    fn step_zoom(&mut self, step: f32, cx: &mut Context<Self>) {
        if let Some(page_sizes) = self.page_sizes() {
            let factor = self.zoom_factor(&page_sizes) * step;
            self.set_zoom(Zoom::Fixed(factor), None, cx);
        }
    }

    fn zoom_in(&mut self, _: &ZoomIn, _: &mut Window, cx: &mut Context<Self>) {
        self.step_zoom(ZOOM_STEP, cx);
    }

    fn zoom_out(&mut self, _: &ZoomOut, _: &mut Window, cx: &mut Context<Self>) {
        self.step_zoom(1. / ZOOM_STEP, cx);
    }

    fn fit_width(&mut self, _: &FitWidth, _: &mut Window, cx: &mut Context<Self>) {
        self.set_zoom(Zoom::FitWidth, None, cx);
    }

    fn actual_size(&mut self, _: &ActualSize, _: &mut Window, cx: &mut Context<Self>) {
        self.set_zoom(Zoom::Fixed(1.), None, cx);
    }

    fn handle_pinch(&mut self, event: &PinchEvent, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(page_sizes) = self.page_sizes() {
            let factor = self.zoom_factor(&page_sizes) * (1. + event.delta);
            let anchor = event.position - self.scroll_handle.bounds().origin;
            self.set_zoom(Zoom::Fixed(factor), Some(anchor), cx);
        }
    }

    fn zoom_by_wheel(
        &mut self,
        event: &ScrollWheelEvent,
        view_origin: Point<Pixels>,
        cx: &mut Context<Self>,
    ) {
        let Some(page_sizes) = self.page_sizes() else {
            return;
        };
        let delta = match event.delta {
            ScrollDelta::Pixels(pixels) => f32::from(pixels.y),
            ScrollDelta::Lines(lines) => lines.y * SCROLL_LINE_HEIGHT,
        };
        let step = 1. + delta.abs() * 0.01;
        let step = if delta > 0. { step } else { 1. / step };
        let factor = self.zoom_factor(&page_sizes) * step;
        self.set_zoom(Zoom::Fixed(factor), Some(event.position - view_origin), cx);
    }

    fn scroll_by(&mut self, delta: Point<Pixels>, cx: &mut Context<Self>) {
        let offset = self.scroll_handle.offset();
        self.scroll_to(offset - delta, cx);
    }

    fn scroll_to(&mut self, offset: Point<Pixels>, cx: &mut Context<Self>) {
        let max = self.scroll_handle.max_offset();
        self.scroll_handle.set_offset(point(
            offset.x.clamp(-max.x, px(0.)),
            offset.y.clamp(-max.y, px(0.)),
        ));
        cx.notify();
    }

    fn scroll_up(&mut self, _: &ScrollUp, _: &mut Window, cx: &mut Context<Self>) {
        self.scroll_by(point(px(0.), -SCROLL_STEP), cx);
    }

    fn scroll_down(&mut self, _: &ScrollDown, _: &mut Window, cx: &mut Context<Self>) {
        self.scroll_by(point(px(0.), SCROLL_STEP), cx);
    }

    fn scroll_left(&mut self, _: &ScrollLeft, _: &mut Window, cx: &mut Context<Self>) {
        self.scroll_by(point(-SCROLL_STEP, px(0.)), cx);
    }

    fn scroll_right(&mut self, _: &ScrollRight, _: &mut Window, cx: &mut Context<Self>) {
        self.scroll_by(point(SCROLL_STEP, px(0.)), cx);
    }

    fn page_up(&mut self, _: &PageUp, _: &mut Window, cx: &mut Context<Self>) {
        let step = (self.viewport_size.height - SCROLL_STEP).max(SCROLL_STEP);
        self.scroll_by(point(px(0.), -step), cx);
    }

    fn page_down(&mut self, _: &PageDown, _: &mut Window, cx: &mut Context<Self>) {
        let step = (self.viewport_size.height - SCROLL_STEP).max(SCROLL_STEP);
        self.scroll_by(point(px(0.), step), cx);
    }

    fn scroll_to_top(&mut self, _: &ScrollToTop, _: &mut Window, cx: &mut Context<Self>) {
        let offset = self.scroll_handle.offset();
        self.scroll_to(point(offset.x, px(0.)), cx);
    }

    fn scroll_to_bottom(&mut self, _: &ScrollToBottom, _: &mut Window, cx: &mut Context<Self>) {
        let offset = self.scroll_handle.offset();
        self.scroll_to(point(offset.x, -self.scroll_handle.max_offset().y), cx);
    }

    /// The page in the middle of the view and the page count, both counted
    /// from 1.
    fn current_page(&self) -> Option<(usize, usize)> {
        let page_count = self.layouts.len();
        if page_count == 0 {
            return None;
        }
        let offset = self.scroll_handle.offset();
        let max = self.scroll_handle.max_offset();
        // Short last pages never reach the middle of the view.
        if max.y > px(0.) && -offset.y >= max.y - px(1.) {
            return Some((page_count, page_count));
        }
        let middle = -offset.y + self.viewport_size.height / 2.;
        let index = self
            .layouts
            .partition_point(|layout| layout.top + layout.size.height < middle)
            .min(page_count - 1);
        Some((index + 1, page_count))
    }

    /// The page under a window position and the point on it, clamped to the
    /// nearest page so a drag past an edge still extends the selection.
    fn page_point_at(&self, position: Point<Pixels>) -> Option<(usize, Point<f32>)> {
        let last_index = self.layouts.len().checked_sub(1)?;
        let content = position - self.scroll_handle.bounds().origin - self.scroll_handle.offset();
        let index = self
            .layouts
            .partition_point(|layout| layout.top + layout.size.height < content.y)
            .min(last_index);
        let layout = &self.layouts[index];
        let left = (self.column_width - layout.size.width) / 2.;
        let x = f32::from((content.x - left).clamp(px(0.), layout.size.width));
        let y = f32::from((content.y - layout.top).clamp(px(0.), layout.size.height));
        Some((index, point(x / self.rendered_zoom, y / self.rendered_zoom)))
    }

    fn handle_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.focus_handle.focus(window, cx);
        let Some((page_index, position)) = self.page_point_at(event.position) else {
            return;
        };
        let DocumentState::Ready { text_document, .. } = &self.document else {
            return;
        };
        let granularity = match event.click_count {
            2 => Some(Granularity::Word),
            3.. => Some(Granularity::Line),
            _ => None,
        };
        self.selection = granularity
            .and_then(|granularity| text_document.select_at(page_index, position, granularity));
        self.drag_start = granularity.is_none().then_some((page_index, position));
        cx.notify();
    }

    fn handle_mouse_move(
        &mut self,
        event: &MouseMoveEvent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(start) = self.drag_start else {
            return;
        };
        if event.pressed_button != Some(MouseButton::Left) {
            self.drag_start = None;
            return;
        }
        let Some(end) = self.page_point_at(event.position) else {
            return;
        };
        let DocumentState::Ready { text_document, .. } = &self.document else {
            return;
        };
        self.selection = text_document.select(start, end);
        cx.notify();
    }

    fn handle_mouse_up(&mut self, _: &MouseUpEvent, _: &mut Window, _: &mut Context<Self>) {
        self.drag_start = None;
    }

    fn copy(&mut self, _: &Copy, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(selection) = &self.selection
            && !selection.text.is_empty()
        {
            cx.write_to_clipboard(ClipboardItem::new_string(selection.text.clone()));
        }
    }

    fn select_all(&mut self, _: &SelectAll, _: &mut Window, cx: &mut Context<Self>) {
        if let DocumentState::Ready { text_document, .. } = &self.document {
            self.selection = text_document.select_all();
            cx.notify();
        }
    }

    /// Scrolls just enough to bring a rectangle into view, a third of the
    /// way down so the lines around it show too.
    fn scroll_to_rect(&mut self, rect: &PageRect, cx: &mut Context<Self>) {
        let Some(layout) = self.layouts.get(rect.page) else {
            return;
        };
        let zoom = self.rendered_zoom;
        let top = layout.top + px(rect.bounds.origin.y * zoom);
        let bottom = top + px(rect.bounds.size.height * zoom);
        let left = (self.column_width - layout.size.width) / 2. + px(rect.bounds.origin.x * zoom);
        let right = left + px(rect.bounds.size.width * zoom);
        let viewport = self.viewport_size;
        let mut offset = self.scroll_handle.offset();
        if top < -offset.y || bottom > -offset.y + viewport.height {
            offset.y = -(top - viewport.height / 3.);
        }
        if left < -offset.x || right > -offset.x + viewport.width {
            offset.x = -(left - viewport.width / 3.);
        }
        self.scroll_to(offset, cx);
    }

    fn drop_pages_outside(&mut self, kept: Range<usize>, window: &mut Window) {
        let dropped: Vec<usize> = self
            .page_images
            .keys()
            .copied()
            .filter(|index| !kept.contains(index))
            .collect();
        for index in dropped {
            if let Some(page) = self.page_images.remove(&index) {
                window.drop_image(page.image).log_err();
            }
        }
    }

    /// Renders one page at a time in the background, so scrolling quickly
    /// past many pages never queues up work for pages already out of view.
    fn render_next_page(
        &mut self,
        mut candidates: impl Iterator<Item = usize>,
        scale: f32,
        document: &Arc<Mutex<PdfDocument>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.render_task.is_some() {
            return;
        }
        let Some(index) = candidates.find(|index| {
            !self.failed_pages.contains(index)
                && self
                    .page_images
                    .get(index)
                    .is_none_or(|page| page.scale != scale)
        }) else {
            return;
        };
        let document = document.clone();
        let generation = self.document_generation;
        let render = cx.background_spawn(async move { document.lock().render_page(index, scale) });
        self.render_task = Some(cx.spawn_in(window, async move |this, cx| {
            let result = render.await;
            this.update_in(cx, |this, window, cx| {
                this.render_task = None;
                match result {
                    Ok(image) => {
                        let scale = if generation == this.document_generation {
                            scale
                        } else {
                            f32::NAN
                        };
                        let page = PageImage {
                            image: Arc::new(image),
                            scale,
                        };
                        if let Some(previous) = this.page_images.insert(index, page) {
                            window.drop_image(previous.image).log_err();
                        }
                    }
                    Err(error) => {
                        log::error!("failed to render PDF page {}: {error:#}", index + 1);
                        this.failed_pages.insert(index);
                    }
                }
                cx.notify();
            })
            .log_err();
        }));
    }

    fn render_pages(
        &mut self,
        document: &Arc<Mutex<PdfDocument>>,
        page_sizes: &[Size<f32>],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let zoom = self.zoom_factor(page_sizes);
        self.layouts = page_layouts(page_sizes, zoom);
        self.rendered_zoom = zoom;

        let viewport_height = self.viewport_size.height;
        let mut kept = 0..0;
        if self.viewport_size.width > px(0.) && viewport_height > px(0.) {
            let top = -self.scroll_handle.offset().y;
            let bottom = top + viewport_height;
            let visible = pages_in_range(&self.layouts, top, bottom);
            let nearby = pages_in_range(
                &self.layouts,
                top - viewport_height,
                bottom + viewport_height,
            );
            kept = pages_in_range(
                &self.layouts,
                top - viewport_height * 3.,
                bottom + viewport_height * 3.,
            );
            self.drop_pages_outside(kept.clone(), window);
            let scale = zoom * window.scale_factor();
            self.render_next_page(visible.chain(nearby), scale, document, window, cx);
        }

        let widest_page = self
            .layouts
            .iter()
            .map(|layout| layout.size.width)
            .max()
            .unwrap_or_default();
        self.column_width = (widest_page + PAGE_MARGIN * 2.).max(self.viewport_size.width);

        let mut highlights: HashMap<usize, Vec<(Bounds<f32>, Hsla)>> = HashMap::default();
        for (match_index, search_match) in self.search_matches.iter().enumerate() {
            let color = if Some(match_index) == self.active_match {
                ACTIVE_MATCH_COLOR
            } else {
                MATCH_COLOR
            };
            for rect in search_match
                .rects
                .iter()
                .filter(|rect| kept.contains(&rect.page))
            {
                highlights
                    .entry(rect.page)
                    .or_default()
                    .push((rect.bounds, color));
            }
        }
        if let Some(selection) = &self.selection {
            for rect in selection
                .rects
                .iter()
                .filter(|rect| kept.contains(&rect.page))
            {
                highlights
                    .entry(rect.page)
                    .or_default()
                    .push((rect.bounds, SELECTION_COLOR));
            }
        }

        let pages =
            self.layouts.iter().enumerate().map(|(index, layout)| {
                div()
                    .flex_none()
                    .relative()
                    .w(layout.size.width)
                    .h(layout.size.height)
                    .bg(gpui::white())
                    .shadow_sm()
                    .cursor(CursorStyle::IBeam)
                    .when_some(self.page_images.get(&index), |page, image| {
                        page.child(img(image.image.clone()).size_full())
                    })
                    .children(highlights.remove(&index).into_iter().flatten().map(
                        |(bounds, color)| {
                            div()
                                .absolute()
                                .left(px(bounds.origin.x * zoom))
                                .top(px(bounds.origin.y * zoom))
                                .w(px(bounds.size.width * zoom))
                                .h(px(bounds.size.height * zoom))
                                .bg(color)
                        },
                    ))
            });

        div()
            .id("pdf-pages")
            .size_full()
            .overflow_scroll()
            .track_scroll(&self.scroll_handle)
            .on_mouse_down(MouseButton::Left, cx.listener(Self::handle_mouse_down))
            .on_mouse_move(cx.listener(Self::handle_mouse_move))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::handle_mouse_up))
            .child(
                v_flex()
                    .flex_none()
                    .w(self.column_width)
                    .items_center()
                    .gap(PAGE_GAP)
                    .py(PAGE_MARGIN)
                    .children(pages),
            )
            .custom_scrollbars(
                Scrollbars::for_settings::<EditorSettingsScrollbarProxy>()
                    .tracked_scroll_handle(&self.scroll_handle),
                window,
                cx,
            )
            .into_any_element()
    }
}

fn page_layouts(page_sizes: &[Size<f32>], zoom: f32) -> Vec<PageLayout> {
    let mut top = PAGE_MARGIN;
    page_sizes
        .iter()
        .map(|page_size| {
            let layout = PageLayout {
                top,
                size: size(px(page_size.width * zoom), px(page_size.height * zoom)),
            };
            top += layout.size.height + PAGE_GAP;
            layout
        })
        .collect()
}

/// The pages that overlap the vertical span from `top` to `bottom`.
fn pages_in_range(layouts: &[PageLayout], top: Pixels, bottom: Pixels) -> Range<usize> {
    let start = layouts.partition_point(|layout| layout.top + layout.size.height < top);
    let end = layouts.partition_point(|layout| layout.top <= bottom);
    start..end.max(start)
}

fn search_regex(
    query: &str,
    is_regex: bool,
    whole_word: bool,
    case_sensitive: bool,
) -> Option<Regex> {
    if query.is_empty() {
        return None;
    }
    let pattern = if is_regex {
        query.to_string()
    } else {
        regex::escape(query)
    };
    let pattern = if whole_word {
        format!(r"\b(?:{pattern})\b")
    } else {
        pattern
    };
    // An unfinished regex is normal while typing, so it is not an error.
    RegexBuilder::new(&pattern)
        .case_insensitive(!case_sensitive)
        .build()
        .ok()
}

impl Render for PdfView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let body = match &self.document {
            DocumentState::Ready {
                render_document,
                page_sizes,
                ..
            } => {
                let (document, page_sizes) = (render_document.clone(), page_sizes.clone());
                self.render_pages(&document, &page_sizes, window, cx)
            }
            DocumentState::Loading => message(Label::new("Loading…").color(Color::Muted)),
            DocumentState::Failed(error) => message(
                v_flex()
                    .items_center()
                    .gap_2()
                    .child(Label::new("Could not open the PDF"))
                    .child(
                        Label::new(error.clone())
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    ),
            ),
        };

        let view = cx.entity();
        div()
            .track_focus(&self.focus_handle)
            .key_context("PdfViewer")
            .on_action(cx.listener(Self::zoom_in))
            .on_action(cx.listener(Self::zoom_out))
            .on_action(cx.listener(Self::fit_width))
            .on_action(cx.listener(Self::actual_size))
            .on_action(cx.listener(Self::scroll_up))
            .on_action(cx.listener(Self::scroll_down))
            .on_action(cx.listener(Self::scroll_left))
            .on_action(cx.listener(Self::scroll_right))
            .on_action(cx.listener(Self::page_up))
            .on_action(cx.listener(Self::page_down))
            .on_action(cx.listener(Self::scroll_to_top))
            .on_action(cx.listener(Self::scroll_to_bottom))
            .on_action(cx.listener(Self::copy))
            .on_action(cx.listener(Self::select_all))
            .on_pinch(cx.listener(Self::handle_pinch))
            .size_full()
            .relative()
            .bg(cx.theme().colors().editor_background)
            .child(
                canvas(
                    {
                        let view = view.clone();
                        move |bounds, window, cx| {
                            // Page layout depends on the view's size, which is
                            // only known after layout, so a change has to
                            // trigger another render.
                            view.update(cx, |this, cx| {
                                if this.viewport_size != bounds.size {
                                    this.viewport_size = bounds.size;
                                    cx.notify();
                                }
                            });
                            window.insert_hitbox(bounds, HitboxBehavior::Normal)
                        }
                    },
                    move |bounds, hitbox, window, _| {
                        // Runs before the page list scrolls, so cmd or ctrl
                        // with the wheel zooms instead.
                        window.on_mouse_event(
                            move |event: &ScrollWheelEvent, phase, window, cx| {
                                if phase == DispatchPhase::Capture
                                    && (event.modifiers.platform || event.modifiers.control)
                                    && hitbox.is_hovered(window)
                                {
                                    view.update(cx, |this, cx| {
                                        this.zoom_by_wheel(event, bounds.origin, cx)
                                    });
                                    cx.stop_propagation();
                                }
                            },
                        );
                    },
                )
                .absolute()
                .size_full(),
            )
            .child(body)
    }
}

fn message(content: impl IntoElement) -> AnyElement {
    h_flex()
        .size_full()
        .justify_center()
        .child(content)
        .into_any_element()
}

impl EventEmitter<()> for PdfView {}
impl EventEmitter<SearchEvent> for PdfView {}

impl Focusable for PdfView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Item for PdfView {
    type Event = ();

    fn for_each_project_item(
        &self,
        cx: &App,
        f: &mut dyn FnMut(gpui::EntityId, &dyn project::ProjectItem),
    ) {
        f(self.pdf.entity_id(), self.pdf.read(cx))
    }

    fn tab_content(&self, params: TabContentParams, _: &Window, cx: &App) -> AnyElement {
        Label::new(self.tab_content_text(params.detail.unwrap_or_default(), cx))
            .single_line()
            .color(params.text_color())
            .when(params.preview, |label| label.italic())
            .into_any_element()
    }

    fn tab_content_text(&self, _: usize, cx: &App) -> SharedString {
        self.pdf.read(cx).file_name()
    }

    fn tab_tooltip_text(&self, cx: &App) -> Option<SharedString> {
        let abs_path = self.pdf.read(cx).abs_path.compact();
        Some(abs_path.to_string_lossy().into_owned().into())
    }

    fn tab_icon(&self, _: &Window, cx: &App) -> Option<Icon> {
        let abs_path = &self.pdf.read(cx).abs_path;
        ItemSettings::get_global(cx)
            .file_icons
            .then(|| FileIcons::get_icon(abs_path, cx))
            .flatten()
            .map(Icon::from_path)
    }

    fn breadcrumb_location(&self, cx: &App) -> ToolbarItemLocation {
        if EditorSettings::get_global(cx).toolbar.breadcrumbs {
            ToolbarItemLocation::PrimaryLeft
        } else {
            ToolbarItemLocation::Hidden
        }
    }

    fn breadcrumbs(&self, cx: &App) -> Option<(Vec<HighlightedText>, Option<Font>)> {
        let project = self.project.read(cx);
        let project_path = &self.pdf.read(cx).project_path;
        let mut path = project_path.path.to_rel_path_buf();
        if project.visible_worktrees(cx).count() > 1
            && let Some(worktree) = project.worktree_for_id(project_path.worktree_id, cx)
        {
            path = worktree.read(cx).root_name().join(&path);
        }
        let text = path.display(project.path_style(cx)).to_string();
        let font = ThemeSettings::get_global(cx).buffer_font.clone();
        Some((
            vec![HighlightedText {
                text: text.into(),
                highlights: vec![],
            }],
            Some(font),
        ))
    }

    fn as_searchable(
        &self,
        handle: &Entity<Self>,
        _: &App,
    ) -> Option<Box<dyn SearchableItemHandle>> {
        Some(Box::new(handle.clone()))
    }

    fn can_split(&self) -> bool {
        true
    }

    fn clone_on_split(
        &self,
        _: Option<WorkspaceId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Option<Entity<Self>>> {
        let (pdf, project, zoom) = (self.pdf.clone(), self.project.clone(), self.zoom);
        Task::ready(Some(cx.new(|cx| Self::new(pdf, project, zoom, window, cx))))
    }

    fn buffer_kind(&self, _: &App) -> workspace::item::ItemBufferKind {
        workspace::item::ItemBufferKind::Singleton
    }
}

impl SearchableItem for PdfView {
    type Match = PdfMatch;

    fn supported_options(&self) -> SearchOptions {
        SearchOptions {
            case: true,
            word: true,
            regex: true,
            replacement: false,
            selection: false,
            select_all: false,
            find_in_results: false,
        }
    }

    fn clear_matches(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.search_matches.clear();
        self.active_match = None;
        cx.notify();
    }

    fn update_matches(
        &mut self,
        matches: &[PdfMatch],
        active_match_index: Option<usize>,
        _: SearchToken,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.search_matches = matches.to_vec();
        self.active_match = active_match_index;
        cx.notify();
    }

    fn query_suggestion(
        &mut self,
        _: Option<SeedQuerySetting>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> String {
        self.selection
            .as_ref()
            .map(|selection| selection.text.trim())
            .filter(|text| !text.contains('\n'))
            .unwrap_or_default()
            .to_string()
    }

    fn activate_match(
        &mut self,
        index: usize,
        matches: &[PdfMatch],
        _: SearchToken,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.active_match = Some(index);
        if let Some(rect) = matches.get(index).and_then(|found| found.rects.first()) {
            let rect = rect.clone();
            self.scroll_to_rect(&rect, cx);
        }
        cx.notify();
    }

    fn select_matches(
        &mut self,
        _: &[PdfMatch],
        _: SearchToken,
        _: &mut Window,
        _: &mut Context<Self>,
    ) {
    }

    fn replace(
        &mut self,
        _: &PdfMatch,
        _: &SearchQuery,
        _: SearchToken,
        _: &mut Window,
        _: &mut Context<Self>,
    ) {
    }

    fn find_matches(
        &mut self,
        query: Arc<SearchQuery>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Vec<PdfMatch>> {
        let DocumentState::Ready {
            render_document, ..
        } = &self.document
        else {
            return Task::ready(Vec::new());
        };
        let Some(regex) = search_regex(
            query.as_str(),
            query.is_regex(),
            query.whole_word(),
            query.case_sensitive(),
        ) else {
            return Task::ready(Vec::new());
        };
        let document = render_document.clone();
        cx.background_spawn(async move {
            document
                .lock()
                .find(&regex)
                .into_iter()
                .map(|rects| PdfMatch {
                    rects: rects.into(),
                })
                .collect()
        })
    }

    /// Starts from the page in view, so the first match shown is the next
    /// one after where the reader is.
    fn active_match_index(
        &mut self,
        direction: Direction,
        matches: &[PdfMatch],
        _: SearchToken,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<usize> {
        if matches.is_empty() {
            return None;
        }
        if let Some(active_match) = self.active_match
            && active_match < matches.len()
        {
            return Some(active_match);
        }
        let current_page = self.current_page().map_or(0, |(page, _)| page - 1);
        let first_page = |found: &PdfMatch| found.rects.first().map_or(0, |rect| rect.page);
        Some(match direction {
            Direction::Next => matches
                .iter()
                .position(|found| first_page(found) >= current_page)
                .unwrap_or(0),
            Direction::Prev => matches
                .iter()
                .rposition(|found| first_page(found) <= current_page)
                .unwrap_or(matches.len() - 1),
        })
    }
}

impl ProjectItem for PdfView {
    type Item = PdfItem;

    fn for_project_item(
        project: Entity<Project>,
        _: Option<&Pane>,
        item: Entity<Self::Item>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::new(item, project, Zoom::FitWidth, window, cx)
    }

    fn for_broken_project_item(
        abs_path: &Path,
        is_local: bool,
        error: &anyhow::Error,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<InvalidItemView> {
        Some(InvalidItemView::new(abs_path, is_local, error, window, cx))
    }
}

impl SerializableItem for PdfView {
    fn serialized_item_kind() -> &'static str {
        "PdfView"
    }

    fn deserialize(
        project: Entity<Project>,
        _workspace: WeakEntity<Workspace>,
        workspace_id: WorkspaceId,
        item_id: ItemId,
        window: &mut Window,
        cx: &mut App,
    ) -> Task<Result<Entity<Self>>> {
        let db = PdfViewerDb::global(cx);
        window.spawn(cx, async move |cx| {
            let abs_path = db
                .get_pdf_path(item_id, workspace_id)?
                .context("No PDF path found")?;
            // For a remote project this finds the path on the host.
            let (worktree, path) = project
                .update(cx, |project, cx| {
                    project.find_or_create_worktree(abs_path, false, cx)
                })
                .await
                .context("Path not found")?;
            let project_path = ProjectPath {
                worktree_id: worktree.read_with(cx, |worktree, _| worktree.id()),
                path,
            };
            let open = cx
                .update(|_, cx| {
                    <PdfItem as project::ProjectItem>::try_open(&project, &project_path, cx)
                })?
                .context("Not a PDF")?;
            let pdf = open.await?;
            cx.update(|window, cx| {
                cx.new(|cx| PdfView::new(pdf, project, Zoom::FitWidth, window, cx))
            })
        })
    }

    fn cleanup(
        workspace_id: WorkspaceId,
        alive_items: Vec<ItemId>,
        _: &mut Window,
        cx: &mut App,
    ) -> Task<Result<()>> {
        let db = PdfViewerDb::global(cx);
        delete_unloaded_items(alive_items, workspace_id, "pdf_viewers", &db, cx)
    }

    fn serialize(
        &mut self,
        workspace: &mut Workspace,
        item_id: ItemId,
        _closing: bool,
        cx: &mut Context<Self>,
    ) -> Option<Task<Result<()>>> {
        let workspace_id = workspace.database_id()?;
        let abs_path = self.pdf.read(cx).abs_path.clone();
        let db = PdfViewerDb::global(cx);
        Some(cx.background_spawn(
            async move { db.save_pdf_path(item_id, workspace_id, abs_path).await },
        ))
    }

    fn should_serialize(&self, _: &Self::Event) -> bool {
        false
    }
}

pub struct PdfViewToolbarControls {
    pdf_view: Option<WeakEntity<PdfView>>,
    _subscription: Option<Subscription>,
}

impl PdfViewToolbarControls {
    pub fn new() -> Self {
        Self {
            pdf_view: None,
            _subscription: None,
        }
    }
}

impl Render for PdfViewToolbarControls {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(pdf_view) = self.pdf_view.as_ref().and_then(|view| view.upgrade()) else {
            return div().into_any_element();
        };
        let view = pdf_view.read(cx);
        let page_label = view
            .current_page()
            .map(|(page, page_count)| format!("Page {page} of {page_count}"));
        let zoom_label = format!("{}%", (view.rendered_zoom * 100.).round() as i32);
        let on_view = |pdf_view: &Entity<PdfView>,
                       action: fn(&mut PdfView, &mut Context<PdfView>)| {
            let pdf_view = pdf_view.downgrade();
            move |_: &gpui::ClickEvent, _: &mut Window, cx: &mut App| {
                pdf_view.update(cx, action).log_err();
            }
        };

        h_flex()
            .gap_1()
            .when_some(page_label, |this, label| {
                this.child(
                    div()
                        .pr_2()
                        .child(Label::new(label).size(LabelSize::Small).color(Color::Muted)),
                )
            })
            .child(
                IconButton::new("pdf-zoom-out", IconName::Dash)
                    .icon_size(IconSize::Small)
                    .tooltip(|_, cx| Tooltip::for_action("Zoom Out", &ZoomOut, cx))
                    .on_click(on_view(&pdf_view, |view, cx| {
                        view.step_zoom(1. / ZOOM_STEP, cx)
                    })),
            )
            .child(Label::new(zoom_label).size(LabelSize::Small))
            .child(
                IconButton::new("pdf-zoom-in", IconName::Plus)
                    .icon_size(IconSize::Small)
                    .tooltip(|_, cx| Tooltip::for_action("Zoom In", &ZoomIn, cx))
                    .on_click(on_view(&pdf_view, |view, cx| view.step_zoom(ZOOM_STEP, cx))),
            )
            .child(
                IconButton::new("pdf-fit-width", IconName::Maximize)
                    .icon_size(IconSize::Small)
                    .tooltip(|_, cx| Tooltip::for_action("Fit Width", &FitWidth, cx))
                    .on_click(on_view(&pdf_view, |view, cx| {
                        view.set_zoom(Zoom::FitWidth, None, cx)
                    })),
            )
            .into_any_element()
    }
}

impl EventEmitter<ToolbarItemEvent> for PdfViewToolbarControls {}

impl ToolbarItemView for PdfViewToolbarControls {
    fn set_active_pane_item(
        &mut self,
        active_pane_item: Option<&dyn ItemHandle>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> ToolbarItemLocation {
        self.pdf_view = None;
        self._subscription = None;
        if let Some(view) = active_pane_item.and_then(|item| item.downcast::<PdfView>()) {
            self._subscription = Some(cx.observe(&view, |_, _, cx| cx.notify()));
            self.pdf_view = Some(view.downgrade());
            cx.notify();
            return ToolbarItemLocation::PrimaryRight;
        }
        ToolbarItemLocation::Hidden
    }
}

mod persistence {
    use std::path::PathBuf;

    use db::{
        query,
        sqlez::{domain::Domain, thread_safe_connection::ThreadSafeConnection},
        sqlez_macros::sql,
    };
    use workspace::{ItemId, WorkspaceDb, WorkspaceId};

    pub struct PdfViewerDb(ThreadSafeConnection);

    impl Domain for PdfViewerDb {
        const NAME: &str = stringify!(PdfViewerDb);

        const MIGRATIONS: &[&str] = &[sql!(
                CREATE TABLE pdf_viewers (
                    workspace_id INTEGER,
                    item_id INTEGER UNIQUE,

                    pdf_path BLOB,

                    PRIMARY KEY(workspace_id, item_id),
                    FOREIGN KEY(workspace_id) REFERENCES workspaces(workspace_id)
                    ON DELETE CASCADE
                ) STRICT;
        )];
    }

    db::static_connection!(PdfViewerDb, [WorkspaceDb]);

    impl PdfViewerDb {
        query! {
            pub async fn save_pdf_path(
                item_id: ItemId,
                workspace_id: WorkspaceId,
                pdf_path: PathBuf
            ) -> Result<()> {
                INSERT OR REPLACE INTO pdf_viewers(item_id, workspace_id, pdf_path)
                VALUES (?, ?, ?)
            }
        }

        query! {
            pub fn get_pdf_path(item_id: ItemId, workspace_id: WorkspaceId) -> Result<Option<PathBuf>> {
                SELECT pdf_path
                FROM pdf_viewers
                WHERE item_id = ? AND workspace_id = ?
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fs::FakeFs;
    use gpui::TestAppContext;
    use remote::RemoteClient;
    use remote_server::{HeadlessAppState, HeadlessProject};
    use serde_json::json;
    use settings::SettingsStore;
    use util::{path, rel_path::rel_path};

    fn pdf_bytes(body: &str) -> Vec<u8> {
        format!("%PDF-1.7\n{body}\nstartxref\n0\n%%EOF\n").into_bytes()
    }

    fn open_pdf(
        project: &Entity<Project>,
        project_path: ProjectPath,
        cx: &mut TestAppContext,
    ) -> Option<Task<Result<Entity<PdfItem>>>> {
        cx.update(|cx| <PdfItem as project::ProjectItem>::try_open(project, &project_path, cx))
    }

    fn first_worktree_id(
        project: &Entity<Project>,
        cx: &mut TestAppContext,
    ) -> project::WorktreeId {
        project.read_with(cx, |project, cx| {
            project
                .worktrees(cx)
                .next()
                .expect("project should have a worktree")
                .read(cx)
                .id()
        })
    }

    async fn open_local_pdf(
        file_name: &str,
        bytes: Vec<u8>,
        cx: &mut TestAppContext,
    ) -> (Arc<FakeFs>, Entity<Project>, Entity<PdfItem>) {
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
        });
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(path!("/root"), json!({ "notes.txt": "text" }))
            .await;
        fs.insert_file(Path::new(path!("/root")).join(file_name), bytes)
            .await;
        let project = Project::test(fs.clone(), [Path::new(path!("/root"))], cx).await;
        let pdf_path = ProjectPath {
            worktree_id: first_worktree_id(&project, cx),
            path: rel_path(file_name).into(),
        };
        let item = open_pdf(&project, pdf_path, cx)
            .expect("a PDF file should be claimed by the PDF viewer")
            .await
            .expect("local PDF should load");
        (fs, project, item)
    }

    #[test]
    fn test_complete_pdf_needs_header_and_trailer() {
        let whole = pdf_bytes("body");
        assert!(is_complete_pdf(&whole));
        assert!(!is_complete_pdf(&whole[..whole.len() - 4]));
        assert!(!is_complete_pdf(b"not a pdf, though it says %%EOF"));
        assert!(!is_complete_pdf(b""));
    }

    #[test]
    fn test_pages_in_range() {
        let layouts = page_layouts(&[size(100., 100.); 4], 1.);
        // Page tops are 16, 128, 240 and 352, each 100 tall.
        assert_eq!(pages_in_range(&layouts, px(0.), px(50.)), 0..1);
        assert_eq!(pages_in_range(&layouts, px(120.), px(130.)), 1..2);
        assert_eq!(pages_in_range(&layouts, px(100.), px(250.)), 0..3);
        assert_eq!(pages_in_range(&layouts, px(500.), px(900.)), 4..4);
        assert_eq!(pages_in_range(&layouts, px(-900.), px(-500.)), 0..0);
    }

    #[test]
    fn test_search_regex_follows_the_search_options() {
        let plain = search_regex("a.b", false, false, false).expect("valid query");
        assert!(plain.is_match("x A.B y"));
        assert!(!plain.is_match("axb"));

        let pattern = search_regex("a.b", true, false, false).expect("valid regex");
        assert!(pattern.is_match("axb"));

        let word = search_regex("cat", false, true, false).expect("valid query");
        assert!(word.is_match("a cat sat"));
        assert!(!word.is_match("concatenate"));

        let case = search_regex("Cat", false, false, true).expect("valid query");
        assert!(case.is_match("Cat"));
        assert!(!case.is_match("cat"));

        assert!(search_regex("", false, false, false).is_none());
        assert!(search_regex("(unclosed", true, false, false).is_none());
    }

    #[gpui::test]
    async fn test_opens_local_pdf(cx: &mut TestAppContext) {
        let (_fs, project, item) = open_local_pdf("report.PDF", pdf_bytes("local"), cx).await;
        item.read_with(cx, |item, _| {
            assert_eq!(item.bytes.as_ref(), pdf_bytes("local").as_slice());
            assert_eq!(item.file_name(), "report.PDF");
            assert!(item.entry_id.is_some());
        });

        let text_path = ProjectPath {
            worktree_id: first_worktree_id(&project, cx),
            path: rel_path("notes.txt").into(),
        };
        assert!(open_pdf(&project, text_path, cx).is_none());
    }

    #[gpui::test]
    async fn test_reloads_local_pdf_when_it_changes(cx: &mut TestAppContext) {
        let (fs, _project, item) = open_local_pdf("report.pdf", pdf_bytes("v1"), cx).await;
        let reloads = Arc::new(AtomicU64::new(0));
        let _subscription = cx.update(|cx| {
            let reloads = reloads.clone();
            cx.subscribe(&item, move |_, event: &PdfItemEvent, _| match event {
                PdfItemEvent::Reloaded => {
                    reloads.fetch_add(1, Ordering::Relaxed);
                }
            })
        });

        fs.insert_file(path!("/root/report.pdf"), pdf_bytes("v2"))
            .await;
        cx.run_until_parked();

        item.read_with(cx, |item, _| {
            assert_eq!(item.bytes.as_ref(), pdf_bytes("v2").as_slice());
        });
        assert_eq!(reloads.load(Ordering::Relaxed), 1);
    }

    #[gpui::test]
    async fn test_downloads_remote_pdf(cx: &mut TestAppContext, server_cx: &mut TestAppContext) {
        // The client writes the downloaded file on a blocking thread outside
        // the test scheduler, so real time has to pass.
        cx.executor().allow_parking();
        cx.update(|cx| release_channel::init(semver::Version::new(0, 0, 0), cx));
        server_cx.update(|cx| release_channel::init(semver::Version::new(0, 0, 0), cx));

        let server_fs = FakeFs::new(server_cx.executor());
        server_fs
            .insert_tree(path!("/code/project"), json!({ "docs": {} }))
            .await;
        server_fs
            .insert_file(path!("/code/project/docs/report.pdf"), pdf_bytes("remote"))
            .await;

        let (opts, server_session, _) = RemoteClient::fake_server(cx, server_cx);
        server_cx.update(HeadlessProject::init);
        let _headless = server_cx.new(|cx| {
            HeadlessProject::new(
                HeadlessAppState {
                    session: server_session,
                    fs: server_fs.clone(),
                    http_client: Arc::new(http_client::BlockedHttpClient),
                    node_runtime: node_runtime::NodeRuntime::unavailable(),
                    languages: Arc::new(language::LanguageRegistry::new(
                        cx.background_executor().clone(),
                    )),
                    extension_host_proxy: Arc::new(extension::ExtensionHostProxy::new()),
                    startup_time: std::time::Instant::now(),
                },
                false,
                cx,
            )
        });
        let remote_client = RemoteClient::connect_mock(opts, cx).await;
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
        });
        let client = cx.update(|cx| {
            client::Client::new(
                Arc::new(clock::FakeSystemClock::new()),
                http_client::FakeHttpClient::with_404_response(),
                cx,
            )
        });
        let user_store = cx.new(|cx| client::UserStore::new(client.clone(), cx));
        cx.update(|cx| Project::init(&client, cx));
        let project = cx.update(|cx| {
            Project::remote(
                remote_client,
                client,
                node_runtime::NodeRuntime::unavailable(),
                user_store,
                Arc::new(language::LanguageRegistry::test(
                    cx.background_executor().clone(),
                )),
                FakeFs::new(cx.background_executor().clone()),
                false,
                cx,
            )
        });
        project
            .update(cx, |project, cx| {
                project.find_or_create_worktree(path!("/code/project"), true, cx)
            })
            .await
            .expect("remote worktree should open");
        cx.run_until_parked();
        let worktree_id = first_worktree_id(&project, cx);

        let pdf_path = ProjectPath {
            worktree_id,
            path: rel_path("docs/report.pdf").into(),
        };
        let item = open_pdf(&project, pdf_path, cx)
            .expect("a .pdf file should be claimed by the PDF viewer")
            .await
            .expect("remote PDF should download");
        item.read_with(cx, |item, _| {
            assert_eq!(item.bytes.as_ref(), pdf_bytes("remote").as_slice());
            assert_eq!(item.file_name(), "report.pdf");
        });

        // A rewrite on the host reaches the client as a worktree update,
        // and the item downloads the new bytes.
        server_fs
            .insert_file(
                path!("/code/project/docs/report.pdf"),
                pdf_bytes("remote v2"),
            )
            .await;
        let mut reloaded = false;
        for _ in 0..100 {
            cx.run_until_parked();
            reloaded = item.read_with(cx, |item, _| {
                item.bytes.as_ref() == pdf_bytes("remote v2").as_slice()
            });
            if reloaded {
                break;
            }
            cx.executor().advance_clock(READ_RETRY_DELAY);
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            reloaded,
            "the remote PDF should reload after the host rewrote it"
        );

        let own_prefix = format!("{}-", std::process::id());
        let leftovers: Vec<_> = std::fs::read_dir(download_directory())
            .map(|entries| {
                entries
                    .filter_map(|entry| entry.ok())
                    .filter(|entry| entry.file_name().to_string_lossy().starts_with(&own_prefix))
                    .map(|entry| entry.path())
                    .collect()
            })
            .unwrap_or_default();
        assert!(
            leftovers.is_empty(),
            "downloaded copies remain: {leftovers:?}"
        );
    }

    /// A PDF with one line of Helvetica text per page. Each page is given
    /// as (width, height, rotation, text); the text starts at (20, 250) in
    /// PDF space, near the top left of an upright 200 by 300 page.
    #[cfg(target_os = "macos")]
    fn text_pdf(pages: &[(u32, u32, u32, &str)]) -> Vec<u8> {
        let kids: Vec<String> = (0..pages.len())
            .map(|index| format!("{} 0 R", 4 + index * 2))
            .collect();
        let mut objects = vec![
            "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
            format!(
                "<< /Type /Pages /Kids [{}] /Count {} >>",
                kids.join(" "),
                pages.len()
            ),
            "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_string(),
        ];
        for (index, (width, height, rotation, text)) in pages.iter().enumerate() {
            let content_id = 5 + index * 2;
            objects.push(format!(
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {width} {height}] /Rotate {rotation} \
                 /Resources << /Font << /F1 3 0 R >> >> /Contents {content_id} 0 R >>"
            ));
            let stream = format!("BT /F1 24 Tf 20 250 Td ({text}) Tj ET");
            objects.push(format!(
                "<< /Length {} >>\nstream\n{stream}\nendstream",
                stream.len()
            ));
        }
        let mut pdf = b"%PDF-1.4\n".to_vec();
        let mut offsets = Vec::new();
        for (index, object) in objects.iter().enumerate() {
            offsets.push(pdf.len());
            pdf.extend(format!("{} 0 obj\n{object}\nendobj\n", index + 1).as_bytes());
        }
        let xref_offset = pdf.len();
        pdf.extend(format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).as_bytes());
        for offset in offsets {
            pdf.extend(format!("{offset:010} 00000 n \n").as_bytes());
        }
        pdf.extend(
            format!(
                "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref_offset}\n%%EOF\n",
                objects.len() + 1
            )
            .as_bytes(),
        );
        pdf
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn test_finds_and_selects_text_with_pdfkit() {
        let pdf = text_pdf(&[(200, 300, 0, "Hello PDF"), (200, 300, 90, "Rotated words")]);
        let document = PdfDocument::open(&pdf).expect("the test PDF should open");
        assert_eq!(document.page_sizes(), [size(200., 300.), size(300., 200.)]);

        let regex = search_regex("pdf", false, false, false).expect("valid query");
        let matches = document.find(&regex);
        assert_eq!(matches.len(), 1, "one match expected, got {matches:?}");
        let upright = &matches[0][0];
        assert_eq!(upright.page, 0);
        // The baseline sits 50 points below the top edge of the page.
        assert!(
            (20. ..60.).contains(&upright.bounds.origin.y)
                && upright.bounds.origin.x > 20.
                && upright.bounds.size.width > upright.bounds.size.height,
            "unexpected match position {upright:?}"
        );

        let regex = search_regex("Rotated", false, true, true).expect("valid query");
        let matches = document.find(&regex);
        assert_eq!(matches.len(), 1, "one match expected, got {matches:?}");
        let rotated = &matches[0][0];
        assert_eq!(rotated.page, 1);
        // Turned a quarter clockwise, the line runs down the right side.
        assert!(
            rotated.bounds.origin.x > 200.
                && rotated.bounds.origin.y < 100.
                && rotated.bounds.size.height > rotated.bounds.size.width,
            "unexpected match position {rotated:?}"
        );

        let selection = document
            .select((0, point(5., 40.)), (0, point(195., 40.)))
            .expect("dragging across the line should select it");
        assert_eq!(selection.text.trim(), "Hello PDF");
        assert!(selection.rects.iter().all(|rect| rect.page == 0));

        let center = point(
            upright.bounds.origin.x + upright.bounds.size.width / 2.,
            upright.bounds.origin.y + upright.bounds.size.height / 2.,
        );
        let word = document
            .select_at(0, center, Granularity::Word)
            .expect("a double click on a word should select it");
        assert_eq!(word.text.trim(), "PDF");

        let everything = document.select_all().expect("the document has text");
        assert!(everything.text.contains("Hello PDF") && everything.text.contains("Rotated words"));
    }

    #[cfg(target_os = "macos")]
    #[gpui::test]
    async fn test_view_renders_pages_pages_down_and_reloads(cx: &mut TestAppContext) {
        let pdf = text_pdf(&[
            (200, 300, 0, "First"),
            (200, 300, 90, "Second"),
            (200, 300, 0, "Third"),
        ]);
        let (fs, project, item) = open_local_pdf("doc.pdf", pdf, cx).await;
        let (view, cx) = cx
            .add_window_view(|window, cx| PdfView::new(item, project, Zoom::Fixed(1.), window, cx));
        let draw = |cx: &mut gpui::VisualTestContext| {
            for _ in 0..5 {
                cx.run_until_parked();
                cx.update(|window, cx| {
                    window.refresh();
                    window.draw(cx).clear(cx);
                });
            }
        };
        draw(cx);

        let scale_factor = cx.update(|window, _| window.scale_factor());
        view.read_with(cx, |view, _| {
            assert_eq!(
                view.page_sizes().as_deref(),
                Some([size(200., 300.), size(300., 200.), size(200., 300.)].as_slice()),
                "the rotated page should report swapped sides"
            );
            let rotated = view
                .page_images
                .get(&1)
                .expect("visible pages should be rendered");
            let expected = size(
                gpui::DevicePixels::from((300. * scale_factor).round() as i32),
                gpui::DevicePixels::from((200. * scale_factor).round() as i32),
            );
            assert_eq!(rotated.image.size(0), expected);
            assert!(view.failed_pages.is_empty());
            assert_eq!(view.current_page().map(|(_, count)| count), Some(3));
        });

        // Drag across the first page's line of text, which sits 50 points
        // below the page's top edge, then copy it.
        let (page_left, page_top) = view.read_with(cx, |view, _| {
            let layout = &view.layouts[0];
            (
                view.scroll_handle.bounds().origin.x + (view.column_width - layout.size.width) / 2.,
                view.scroll_handle.bounds().origin.y + layout.top,
            )
        });
        let line_y = page_top + px(42.);
        cx.simulate_mouse_down(
            point(page_left + px(5.), line_y),
            MouseButton::Left,
            Default::default(),
        );
        cx.simulate_mouse_move(
            point(page_left + px(195.), line_y),
            MouseButton::Left,
            Default::default(),
        );
        cx.simulate_mouse_up(
            point(page_left + px(195.), line_y),
            MouseButton::Left,
            Default::default(),
        );
        draw(cx);
        view.read_with(cx, |view, _| {
            let selection = view
                .selection
                .as_ref()
                .expect("the drag should select text");
            assert_eq!(selection.text.trim(), "First");
        });
        cx.dispatch_action(Copy);
        assert_eq!(
            cx.read_from_clipboard()
                .and_then(|item| item.text())
                .as_deref()
                .map(str::trim),
            Some("First")
        );

        // Command with the scroll wheel zooms around the pointer instead of
        // scrolling.
        let pointer = point(page_left + px(100.), page_top + px(100.));
        cx.simulate_mouse_move(pointer, None, Default::default());
        let offset_before_zoom = view.read_with(cx, |view, _| view.scroll_handle.offset());
        cx.simulate_event(ScrollWheelEvent {
            position: pointer,
            delta: ScrollDelta::Pixels(point(px(0.), px(50.))),
            modifiers: gpui::Modifiers::command(),
            ..Default::default()
        });
        draw(cx);
        view.read_with(cx, |view, _| {
            assert!(
                view.rendered_zoom > 1.2,
                "zoom should grow, got {}",
                view.rendered_zoom
            );
            assert_ne!(view.scroll_handle.offset(), offset_before_zoom);
        });
        // Large enough that the pages are taller than the window.
        view.update(cx, |view, cx| view.set_zoom(Zoom::Fixed(4.), None, cx));
        cx.dispatch_action(ScrollToTop);
        draw(cx);

        let offset_before = view.read_with(cx, |view, _| view.scroll_handle.offset().y);
        cx.dispatch_action(PageDown);
        draw(cx);
        view.read_with(cx, |view, _| {
            assert!(view.scroll_handle.max_offset().y > px(0.));
            assert!(
                view.scroll_handle.offset().y < offset_before,
                "page down should scroll from {offset_before:?}"
            );
        });
        cx.dispatch_action(ScrollToBottom);
        draw(cx);
        view.read_with(cx, |view, _| {
            assert_eq!(
                view.scroll_handle.offset().y,
                -view.scroll_handle.max_offset().y
            );
            assert_eq!(view.current_page(), Some((3, 3)));
        });

        let generation = view.read_with(cx, |view, _| view.document_generation);
        let updated = text_pdf(&[(200, 300, 0, "Only page")]);
        fs.insert_file(path!("/root/doc.pdf"), updated).await;
        draw(cx);
        view.read_with(cx, |view, _| {
            assert_eq!(view.document_generation, generation + 1);
            assert_eq!(view.page_sizes().map(|sizes| sizes.len()), Some(1));
            assert!(view.page_images.keys().all(|index| *index == 0));
            assert!(view.page_images.values().all(|page| !page.scale.is_nan()));
        });
    }
}
