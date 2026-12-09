use anyhow::{Context as _, Result};
use gpui::{Bounds, Point, RenderImage, Size, point, size};
use image::{Frame, RgbaImage};
use objc2::AnyThread as _;
use objc2::rc::{Retained, autoreleasepool};
use objc2_core_foundation::{CGAffineTransform, CGPoint, CGRect, CGSize};
use objc2_core_graphics::{
    CGBitmapContextCreate, CGColorSpace, CGContext, CGImageAlphaInfo, CGImageByteOrderInfo,
    kCGColorSpaceSRGB,
};
use objc2_foundation::{NSData, NSRange};
use objc2_pdf_kit::{PDFDisplayBox, PDFDocument, PDFPage, PDFSelection};
use regex::Regex;
use smallvec::SmallVec;

use crate::{Granularity, PageRect, TextSelection};

/// Longest side of a rendered page bitmap. A page zoomed past this is drawn
/// from a smaller bitmap and scaled up, which keeps one page under ~150 MB.
const MAX_BITMAP_SIDE: f32 = 6144.0;
/// Stops a search for something like a single letter from building
/// highlight rectangles for every character of a long document.
const MAX_SEARCH_MATCHES: usize = 5000;

pub struct PdfDocument {
    document: Retained<PDFDocument>,
    page_sizes: Vec<Size<f32>>,
}

// SAFETY: PDFKit documents are not safe to use from two threads at once. The
// viewer either keeps a document behind a mutex or only ever uses it on the
// main thread, and retain/release on the underlying object is thread safe.
unsafe impl Send for PdfDocument {}

impl PdfDocument {
    pub fn open(bytes: &[u8]) -> Result<Self> {
        autoreleasepool(|_| {
            let data = NSData::with_bytes(bytes);
            let document = unsafe { PDFDocument::initWithData(PDFDocument::alloc(), &data) }
                .context("PDFKit could not read this file")?;
            if unsafe { document.isLocked() } {
                anyhow::bail!("This PDF is password protected");
            }
            let page_count = unsafe { document.pageCount() };
            let mut page_sizes = Vec::with_capacity(page_count);
            for index in 0..page_count {
                let page = unsafe { document.pageAtIndex(index) }
                    .with_context(|| format!("PDFKit returned no page {index}"))?;
                page_sizes.push(displayed_size(&page));
            }
            Ok(Self {
                document,
                page_sizes,
            })
        })
    }

    /// Page sizes in points, as shown on screen (rotation applied).
    pub fn page_sizes(&self) -> &[Size<f32>] {
        &self.page_sizes
    }

    /// Draws a page at `scale` pixels per point on a white background.
    pub fn render_page(&self, index: usize, scale: f32) -> Result<RenderImage> {
        let page_size = *self
            .page_sizes
            .get(index)
            .with_context(|| format!("page {index} is out of range"))?;
        let longest_side = page_size.width.max(page_size.height).max(1.0);
        let scale = scale.min(MAX_BITMAP_SIDE / longest_side);
        let pixel_width = ((page_size.width * scale).round() as usize).max(1);
        let pixel_height = ((page_size.height * scale).round() as usize).max(1);
        let bytes_per_row = pixel_width * 4;
        let mut pixels = vec![0u8; bytes_per_row * pixel_height];

        autoreleasepool(|_| {
            let page = self.page(index)?;
            let color_space = CGColorSpace::with_name(Some(unsafe { kCGColorSpaceSRGB }))
                .context("failed to create the sRGB color space")?;
            // Premultiplied alpha first with little-endian 32-bit words puts
            // the bytes in memory as B, G, R, A: the order RenderImage expects.
            let bitmap_info =
                CGImageAlphaInfo::PremultipliedFirst.0 | CGImageByteOrderInfo::Order32Little.0;
            let context = unsafe {
                CGBitmapContextCreate(
                    pixels.as_mut_ptr().cast(),
                    pixel_width,
                    pixel_height,
                    8,
                    bytes_per_row,
                    Some(&color_space),
                    bitmap_info,
                )
            }
            .context("failed to create a bitmap context")?;
            CGContext::set_rgb_fill_color(Some(&context), 1.0, 1.0, 1.0, 1.0);
            CGContext::fill_rect(
                Some(&context),
                CGRect::new(
                    CGPoint::new(0.0, 0.0),
                    CGSize::new(pixel_width as f64, pixel_height as f64),
                ),
            );
            CGContext::scale_ctm(
                Some(&context),
                pixel_width as f64 / page_size.width as f64,
                pixel_height as f64 / page_size.height as f64,
            );
            // Applies the page's rotation and crop box origin itself, the
            // same transform `transformForBox` reports.
            unsafe { page.drawWithBox_toContext(PDFDisplayBox::CropBox, &context) };
            anyhow::Ok(())
        })?;

        let buffer = RgbaImage::from_raw(pixel_width as u32, pixel_height as u32, pixels)
            .context("bitmap size does not match its buffer")?;
        Ok(RenderImage::new(SmallVec::from_elem(Frame::new(buffer), 1)))
    }

    /// The text between two points, which may lie on different pages.
    pub fn select(
        &self,
        start: (usize, Point<f32>),
        end: (usize, Point<f32>),
    ) -> Option<TextSelection> {
        autoreleasepool(|_| {
            let start_page = self.page(start.0).ok()?;
            let end_page = self.page(end.0).ok()?;
            let selection = unsafe {
                self.document.selectionFromPage_atPoint_toPage_atPoint(
                    &start_page,
                    self.to_page_space(&start_page, start.0, start.1),
                    &end_page,
                    self.to_page_space(&end_page, end.0, end.1),
                )
            }?;
            self.text_selection(&selection)
        })
    }

    /// The word or line under a point, for double and triple clicks.
    pub fn select_at(
        &self,
        page_index: usize,
        position: Point<f32>,
        granularity: Granularity,
    ) -> Option<TextSelection> {
        autoreleasepool(|_| {
            let page = self.page(page_index).ok()?;
            let position = self.to_page_space(&page, page_index, position);
            let selection = match granularity {
                Granularity::Word => unsafe { page.selectionForWordAtPoint(position) },
                Granularity::Line => unsafe { page.selectionForLineAtPoint(position) },
            }?;
            self.text_selection(&selection)
        })
    }

    pub fn select_all(&self) -> Option<TextSelection> {
        autoreleasepool(|_| {
            let selection = unsafe { self.document.selectionForEntireDocument() }?;
            self.text_selection(&selection)
        })
    }

    /// Every match of `regex` in reading order, each as the rectangles that
    /// cover it line by line.
    pub fn find(&self, regex: &Regex) -> Vec<Vec<PageRect>> {
        let mut matches = Vec::new();
        for page_index in 0..self.page_sizes.len() {
            autoreleasepool(|_| {
                let Ok(page) = self.page(page_index) else {
                    return;
                };
                let Some(text) = (unsafe { page.string() }) else {
                    return;
                };
                let text = text.to_string();
                // Regex offsets count UTF-8 bytes, NSRange counts UTF-16 units.
                let mut byte_offset = 0;
                let mut utf16_offset = 0;
                for found in regex.find_iter(&text) {
                    if matches.len() >= MAX_SEARCH_MATCHES {
                        return;
                    }
                    if found.is_empty() {
                        continue;
                    }
                    utf16_offset += text[byte_offset..found.start()].encode_utf16().count();
                    byte_offset = found.start();
                    let length = found.as_str().encode_utf16().count();
                    let range = NSRange::new(utf16_offset, length);
                    if let Some(selection) = unsafe { page.selectionForRange(range) } {
                        let rects = self.line_rects(&selection);
                        if !rects.is_empty() {
                            matches.push(rects);
                        }
                    }
                }
            });
        }
        matches
    }

    fn page(&self, index: usize) -> Result<Retained<PDFPage>> {
        // `pageAtIndex` raises an Objective-C exception past the last page.
        anyhow::ensure!(
            index < self.page_sizes.len(),
            "page {index} is out of range"
        );
        unsafe { self.document.pageAtIndex(index) }
            .with_context(|| format!("PDFKit returned no page {index}"))
    }

    fn text_selection(&self, selection: &PDFSelection) -> Option<TextSelection> {
        let text = unsafe { selection.string() }?.to_string();
        let rects = self.line_rects(selection);
        (!text.is_empty() || !rects.is_empty()).then_some(TextSelection { text, rects })
    }

    fn line_rects(&self, selection: &PDFSelection) -> Vec<PageRect> {
        let mut rects = Vec::new();
        for line in unsafe { selection.selectionsByLine() }.iter() {
            for page in unsafe { line.pages() }.iter() {
                let page_index = unsafe { self.document.indexForPage(&page) };
                if page_index >= self.page_sizes.len() {
                    continue;
                }
                let bounds = unsafe { line.boundsForPage(&page) };
                if bounds.size.width <= 0.0 || bounds.size.height <= 0.0 {
                    continue;
                }
                rects.push(PageRect {
                    page: page_index,
                    bounds: self.to_displayed_rect(&page, page_index, bounds),
                });
            }
        }
        rects
    }

    /// Displayed page points (top left origin, rotation applied) to PDF page
    /// space (bottom left origin, before rotation).
    fn to_page_space(&self, page: &PDFPage, page_index: usize, position: Point<f32>) -> CGPoint {
        let height = self.page_sizes[page_index].height as f64;
        let transform = unsafe { page.transformForBox(PDFDisplayBox::CropBox) };
        let Some(inverse) = invert(&transform) else {
            return CGPoint::new(position.x as f64, height - position.y as f64);
        };
        apply(&inverse, position.x as f64, height - position.y as f64)
    }

    fn to_displayed_rect(&self, page: &PDFPage, page_index: usize, rect: CGRect) -> Bounds<f32> {
        let height = self.page_sizes[page_index].height as f64;
        let transform = unsafe { page.transformForBox(PDFDisplayBox::CropBox) };
        let (left, bottom) = (rect.origin.x, rect.origin.y);
        let (right, top) = (left + rect.size.width, bottom + rect.size.height);
        let corners = [(left, bottom), (right, bottom), (left, top), (right, top)]
            .map(|(x, y)| apply(&transform, x, y))
            .map(|corner| (corner.x, height - corner.y));
        let min_x = corners
            .iter()
            .map(|corner| corner.0)
            .fold(f64::MAX, f64::min);
        let max_x = corners
            .iter()
            .map(|corner| corner.0)
            .fold(f64::MIN, f64::max);
        let min_y = corners
            .iter()
            .map(|corner| corner.1)
            .fold(f64::MAX, f64::min);
        let max_y = corners
            .iter()
            .map(|corner| corner.1)
            .fold(f64::MIN, f64::max);
        Bounds {
            origin: point(min_x as f32, min_y as f32),
            size: size((max_x - min_x) as f32, (max_y - min_y) as f32),
        }
    }
}

fn displayed_size(page: &PDFPage) -> Size<f32> {
    let bounds = unsafe { page.boundsForBox(PDFDisplayBox::CropBox) };
    let width = bounds.size.width as f32;
    let height = bounds.size.height as f32;
    if unsafe { page.rotation() }.rem_euclid(180) == 90 {
        size(height, width)
    } else {
        size(width, height)
    }
}

fn apply(transform: &CGAffineTransform, x: f64, y: f64) -> CGPoint {
    CGPoint::new(
        transform.a * x + transform.c * y + transform.tx,
        transform.b * x + transform.d * y + transform.ty,
    )
}

fn invert(transform: &CGAffineTransform) -> Option<CGAffineTransform> {
    let determinant = transform.a * transform.d - transform.b * transform.c;
    if determinant.abs() < f64::EPSILON {
        return None;
    }
    Some(CGAffineTransform {
        a: transform.d / determinant,
        b: -transform.b / determinant,
        c: -transform.c / determinant,
        d: transform.a / determinant,
        tx: (transform.c * transform.ty - transform.d * transform.tx) / determinant,
        ty: (transform.b * transform.tx - transform.a * transform.ty) / determinant,
    })
}
