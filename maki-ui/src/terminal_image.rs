use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::fmt::Write as _;
use std::io::{Cursor, IsTerminal, stdout};
use std::num::NonZeroU16;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{LazyLock, Mutex};

use base64::{Engine, engine::general_purpose::STANDARD};
use color_eyre::eyre::{Result, ensure};
use image::codecs::jpeg::JpegEncoder;
use image::codecs::png::{CompressionType, FilterType as PngFilter, PngEncoder};
use image::imageops::FilterType;
use image::{
    ColorType, DynamicImage, ImageDecoder, ImageEncoder, ImageReader, Limits, Rgb, RgbImage,
};
use maki_highlight::pool::{Job, job_thread};
use maki_providers::ImageSource;
use ratatui::buffer::{Buffer, CellDiffOption};
use ratatui::layout::{Rect, Size};
use ratatui::style::Color;
use ratatui_image::{
    FontSize,
    picker::{Picker, ProtocolType},
    sliced::SlicedProtocol,
};
use tokio::sync::oneshot::error::TryRecvError;
use tokio::sync::oneshot::{self, Receiver};

use crate::image::{MAX_IMAGE_BYTES, MAX_IMAGE_PIXELS};
use crate::repaint::Dirty;
use crate::terminal::{self, ImageProtocol};
use crate::theme;

const MAX_IMAGE_ROWS: u16 = 20;
const FALLBACK_FONT_SIZE: FontSize = FontSize::new(10, 20);
const DECODE_THREAD: &str = "inline-image";
const NO_TRACKED_FONT: u32 = 0;
const RGB_BYTES_PER_PIXEL: usize = 3;
const DEFAULT_BG_RGB: [u8; 3] = [0, 0, 0];
const ALPHA_OPAQUE: u8 = u8::MAX;
const ALPHA_ROUNDING: u16 = 127;
const ITERM2_HEADER_SLACK: usize = 128;
/// Frame OSC 1337 with DECSC/DECRC plus a 1-column advance: iTerm2 moves the
/// cursor past the image even when `doNotMoveCursor=1` is set, so restoring
/// and stepping right keeps the cursor aligned with our `ForcedWidth(1)` cell.
const ITERM2_PREFIX: &str = "\x1b7\x1b]1337;File=inline=1;";
const ITERM2_SUFFIX: &str = "\x07\x1b8\x1b[1C";
const ITERM2_JPEG_QUALITIES: [u8; 3] = [85, 70, 55];
/// Keeps base64 OSC 1337 payloads safely below iTerm2's 1 MiB OSC truncation limit.
const MAX_ITERM2_IMAGE_BYTES: usize = 512 * 1024;
const KITTY_PLACEHOLDER: char = '\u{10EEEE}';
const KITTY_CHUNK_BYTES: usize = 3072;
const KITTY_CHUNK_OVERHEAD: usize = 64;
const KITTY_MAX_ID: u32 = 0x00FF_FFFF;
/// Kitty graphics protocol Unicode placeholder row/column diacritics (first
/// `MAX_IMAGE_ROWS` entries from the spec table).
const KITTY_DIACRITICS: [char; 20] = [
    '\u{0305}', '\u{030D}', '\u{030E}', '\u{0310}', '\u{0312}', '\u{033D}', '\u{033E}', '\u{033F}',
    '\u{0346}', '\u{034A}', '\u{034B}', '\u{034C}', '\u{0350}', '\u{0351}', '\u{0352}', '\u{0357}',
    '\u{035B}', '\u{0363}', '\u{0364}', '\u{0365}',
];
static GENERATION: AtomicU64 = AtomicU64::new(0);
static LAST_FONT_SIZE: FontTracker = FontTracker::new();
static NEXT_KITTY_ID: AtomicU32 = AtomicU32::new(0);

/// Decoding gets a thread of its own rather than the highlight one: that one
/// is single threaded to bound syntect's regex cache, and a multi-megabyte
/// decode queued ahead of the transcript's highlight jobs stalls the whole UI.
static DECODE_JOBS: LazyLock<Sender<Job>> = LazyLock::new(|| job_thread(DECODE_THREAD));

pub(crate) fn invalidate() {
    GENERATION.fetch_add(1, Ordering::Relaxed);
}

pub(crate) fn generation() -> u64 {
    GENERATION.load(Ordering::Relaxed)
}

struct FontTracker(AtomicU32);

impl FontTracker {
    const fn new() -> Self {
        Self(AtomicU32::new(NO_TRACKED_FONT))
    }

    fn record(&self, font: FontSize) {
        self.0.store(pack_font_size(font), Ordering::Relaxed);
    }

    fn clear(&self) {
        self.0.store(NO_TRACKED_FONT, Ordering::Relaxed);
    }

    fn is_active(&self) -> bool {
        self.0.load(Ordering::Relaxed) != NO_TRACKED_FONT
    }

    fn changed(&self, font: FontSize) -> bool {
        let previous = self.0.load(Ordering::Relaxed);
        previous != NO_TRACKED_FONT && previous != pack_font_size(font)
    }
}

fn pack_font_size(font: FontSize) -> u32 {
    (u32::from(font.width) << 16) | u32::from(font.height)
}

#[derive(Clone, Copy)]
enum CustomProtocol {
    Iterm2,
    KittyVirtual,
}

#[derive(Clone)]
pub(crate) struct ImagePicker {
    picker: Picker,
    custom: Option<CustomProtocol>,
}

impl ImagePicker {
    #[cfg(test)]
    pub(crate) fn from_ratatui(picker: Picker) -> Self {
        let custom =
            (picker.protocol_type() == ProtocolType::Iterm2).then_some(CustomProtocol::Iterm2);
        Self { picker, custom }
    }

    #[cfg(test)]
    pub(crate) fn kitty_virtual(font: FontSize) -> Self {
        #[allow(deprecated)]
        let mut picker = Picker::from_fontsize(font);
        picker.set_protocol_type(ProtocolType::Kitty);
        Self {
            picker,
            custom: Some(CustomProtocol::KittyVirtual),
        }
    }
}

pub(crate) fn picker(inline_images: bool) -> Option<ImagePicker> {
    if !inline_images || !stdout().is_terminal() {
        LAST_FONT_SIZE.clear();
        return None;
    }
    let Some(protocol) = terminal::image_protocol() else {
        LAST_FONT_SIZE.clear();
        return None;
    };
    let font = current_font_size();
    LAST_FONT_SIZE.record(font);
    #[allow(deprecated)]
    let mut picker = Picker::from_fontsize(font);
    let custom = match protocol {
        ImageProtocol::Kitty => {
            picker.set_protocol_type(ProtocolType::Kitty);
            None
        }
        ImageProtocol::KittyVirtual => {
            picker.set_protocol_type(ProtocolType::Kitty);
            Some(CustomProtocol::KittyVirtual)
        }
        ImageProtocol::Iterm2 => {
            picker.set_protocol_type(ProtocolType::Iterm2);
            Some(CustomProtocol::Iterm2)
        }
    };
    Some(ImagePicker { picker, custom })
}

pub(crate) fn invalidate_if_font_changed() {
    if LAST_FONT_SIZE.is_active() && LAST_FONT_SIZE.changed(current_font_size()) {
        invalidate();
    }
}

fn current_font_size() -> FontSize {
    crossterm::terminal::window_size()
        .ok()
        .map(|size| font_size_from_window(size.columns, size.rows, size.width, size.height))
        .unwrap_or(FALLBACK_FONT_SIZE)
}

fn font_size_from_window(columns: u16, rows: u16, width: u16, height: u16) -> FontSize {
    if columns == 0 || rows == 0 {
        return FALLBACK_FONT_SIZE;
    }
    let font = FontSize::new(width / columns, height / rows);
    if font.width > 0 && font.height > 0 {
        font
    } else {
        FALLBACK_FONT_SIZE
    }
}

pub(crate) struct Iterm2Image {
    width: u16,
    height: u16,
    font_h: u32,
    canvas: RgbImage,
    /// Memoizes `(skip, visible_rows)` slices so scrolling past a partially
    /// clipped image does not re-encode JPEG on every frame.
    cache: Mutex<HashMap<(u16, u16), String>>,
}

impl Iterm2Image {
    pub(crate) fn size(&self) -> Size {
        Size::new(self.width, self.height)
    }

    pub(crate) fn render(&self, skip: u16, area: Rect, buf: &mut Buffer) {
        if self.width > area.width || area.height == 0 || skip >= self.height {
            return;
        }
        let visible_rows = area.height.min(self.height - skip);
        let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        let seq = match cache.entry((skip, visible_rows)) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => {
                let Some(encoded) = self.encode_slice(skip, visible_rows) else {
                    return;
                };
                entry.insert(encoded)
            }
        };
        // Anchor the OSC 1337 payload at the top-left cell and mark the rest
        // of the image rect `Skip` so ratatui does not overwrite the graphic
        // with blank spaces on the same pass.
        if let Some(cell) = buf.cell_mut((area.x, area.y)) {
            cell.set_symbol(seq)
                .set_diff_option(CellDiffOption::ForcedWidth(NonZeroU16::MIN));
        }
        drop(cache);
        for y in area.y..(area.y + visible_rows) {
            for x in area.x..(area.x + self.width) {
                if x == area.x && y == area.y {
                    continue;
                }
                if let Some(cell) = buf.cell_mut((x, y)) {
                    cell.set_diff_option(CellDiffOption::Skip);
                }
            }
        }
    }

    fn encode_slice(&self, skip: u16, visible_rows: u16) -> Option<String> {
        let y_start = usize::from(skip) * self.font_h as usize;
        let px_h = u32::from(visible_rows) * self.font_h;
        let row_bytes = self.canvas.width() as usize * RGB_BYTES_PER_PIXEL;
        let start = y_start * row_bytes;
        let end = start + px_h as usize * row_bytes;
        let raw = &self.canvas.as_raw()[start..end];
        let jpeg = encode_rgb_jpeg(raw, self.canvas.width(), px_h).ok()?;
        Some(format_iterm2_sequence(&jpeg, self.width, visible_rows))
    }
}

pub(crate) struct KittyVirtualImage {
    width: u16,
    height: u16,
    fg: Color,
    transmit: Mutex<Option<String>>,
}

impl KittyVirtualImage {
    pub(crate) fn size(&self) -> Size {
        Size::new(self.width, self.height)
    }

    pub(crate) fn render(&self, skip: u16, area: Rect, buf: &mut Buffer) {
        if area.width == 0 || area.height == 0 || skip >= self.height {
            return;
        }
        let width = self.width.min(area.width);
        let visible_rows = area.height.min(self.height - skip);
        // Emit the one-time `a=T,U=1` upload on the first visible cell; every
        // frame afterward only writes lightweight placeholder cells.
        let mut transmit = self
            .transmit
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        let mut symbol = String::with_capacity(16);
        for y in 0..visible_rows {
            let Some(&row_diacritic) = KITTY_DIACRITICS.get(usize::from(skip + y)) else {
                break;
            };
            for x in 0..width {
                let Some(cell) = buf.cell_mut((area.x + x, area.y + y)) else {
                    continue;
                };
                symbol.clear();
                if let Some(seq) = transmit.take() {
                    symbol.push_str(&seq);
                }
                symbol.push(KITTY_PLACEHOLDER);
                // Per the Kitty placeholder spec, stamping (row, col=0, id_hi=0)
                // on the first column lets the rest of the row use bare U+10EEEE
                // while auto-incrementing the column.
                if x == 0 {
                    symbol.push(row_diacritic);
                    symbol.push(KITTY_DIACRITICS[0]);
                    symbol.push(KITTY_DIACRITICS[0]);
                }
                cell.set_symbol(&symbol)
                    .set_fg(self.fg)
                    .set_diff_option(CellDiffOption::ForcedWidth(NonZeroU16::MIN));
            }
        }
    }
}

pub(crate) enum InlineProtocol {
    KittyVirtual(KittyVirtualImage),
    Iterm2(Iterm2Image),
    Ratatui(SlicedProtocol),
}

impl InlineProtocol {
    pub(crate) fn size(&self) -> Size {
        match self {
            Self::KittyVirtual(image) => image.size(),
            Self::Iterm2(image) => image.size(),
            Self::Ratatui(protocol) => protocol.size(),
        }
    }
}

enum ImageState {
    Idle {
        height: u16,
    },
    Pending {
        width: u16,
        height: u16,
        result: Receiver<Result<InlineProtocol>>,
    },
    Ready {
        width: u16,
        protocol: InlineProtocol,
    },
    Failed,
}

pub(crate) struct InlineImage {
    source: ImageSource,
    state: ImageState,
    /// The line a terminal without graphics gets instead of the pixels, or
    /// `None` where the text around the image already names it. Both the row
    /// count and the row itself read this, so layout and paint cannot disagree.
    fallback: Option<&'static str>,
}

impl InlineImage {
    pub fn new(source: ImageSource, fallback: Option<&'static str>) -> Self {
        Self {
            source,
            state: ImageState::Idle { height: 0 },
            fallback,
        }
    }

    #[cfg(test)]
    pub(crate) fn new_prepared(
        source: ImageSource,
        picker: &ImagePicker,
        width: u16,
    ) -> Result<Self> {
        let protocol = encode(&source, picker, width)?;
        Ok(Self {
            source,
            state: ImageState::Ready { width, protocol },
            fallback: None,
        })
    }

    pub fn source(&self) -> &ImageSource {
        &self.source
    }

    pub fn fallback(&self) -> Option<&'static str> {
        self.fallback
    }

    pub fn height(&self) -> u16 {
        let pixels = match &self.state {
            ImageState::Ready { protocol, .. } => protocol.size().height,
            ImageState::Pending { height, .. } | ImageState::Idle { height } => *height,
            ImageState::Failed => 0,
        };
        pixels.max(u16::from(self.fallback.is_some()))
    }

    pub fn release(&mut self) {
        if !matches!(self.state, ImageState::Failed) {
            self.state = ImageState::Idle {
                height: self.height(),
            };
        }
    }

    pub fn prepare(&mut self, picker: &ImagePicker, width: u16) {
        if width == 0 {
            return;
        }
        match &self.state {
            ImageState::Pending { .. } | ImageState::Failed => return,
            ImageState::Ready {
                width: encoded_width,
                ..
            } if *encoded_width == width => return,
            _ => {}
        }
        let (tx, result) = oneshot::channel();
        let source = self.source.clone();
        let picker = picker.clone();
        self.state = ImageState::Pending {
            width,
            height: self.height(),
            result,
        };
        let _ = DECODE_JOBS.send(Box::new(move || {
            if !tx.is_closed() {
                let _ = tx.send(encode(&source, &picker, width));
            }
        }));
    }

    pub fn poll(&mut self) -> Dirty {
        let ImageState::Pending { width, result, .. } = &mut self.state else {
            return Dirty::NO;
        };
        let result = match result.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return Dirty::NO,
            Err(TryRecvError::Closed) => {
                self.state = ImageState::Failed;
                return Dirty::YES;
            }
        };
        self.state = match result {
            Ok(protocol) => ImageState::Ready {
                width: *width,
                protocol,
            },
            Err(error) => {
                tracing::warn!(%error, "inline image unavailable");
                ImageState::Failed
            }
        };
        Dirty::YES
    }

    pub fn protocol(&self, width: u16) -> Option<&InlineProtocol> {
        match &self.state {
            ImageState::Ready {
                width: encoded_width,
                protocol,
            } if *encoded_width == width => Some(protocol),
            _ => None,
        }
    }
}

fn encode(source: &ImageSource, picker: &ImagePicker, width: u16) -> Result<InlineProtocol> {
    ensure!(
        source.data.len() <= MAX_IMAGE_BYTES.div_ceil(3) * 4,
        "Image exceeds 20MB limit"
    );
    let bytes = STANDARD.decode(source.data.as_ref())?;
    let mut reader = ImageReader::new(Cursor::new(bytes)).with_guessed_format()?;
    let mut limits = Limits::default();
    limits.max_alloc = Some((MAX_IMAGE_PIXELS * 4) as u64);
    reader.limits(limits);
    let decoder = reader.into_decoder()?;
    let (w, h) = decoder.dimensions();
    ensure!(
        u64::from(w) * u64::from(h) <= MAX_IMAGE_PIXELS as u64,
        "Image exceeds pixel limit"
    );
    let image = DynamicImage::from_decoder(decoder)?;
    let font = picker.picker.font_size();
    match picker.custom {
        Some(CustomProtocol::KittyVirtual) => {
            return Ok(InlineProtocol::KittyVirtual(encode_kitty_virtual(
                image, font, width,
            )?));
        }
        Some(CustomProtocol::Iterm2) => {
            return Ok(InlineProtocol::Iterm2(encode_iterm2(image, font, width)?));
        }
        None => {}
    }
    let size = Size::new(
        width.min(u16::MAX / font.width),
        MAX_IMAGE_ROWS.min(u16::MAX / font.height),
    );
    Ok(InlineProtocol::Ratatui(SlicedProtocol::new(
        &picker.picker,
        image,
        Some(size),
    )?))
}

fn background_rgb() -> [u8; 3] {
    match theme::current().background {
        Color::Rgb(r, g, b) => [r, g, b],
        _ => DEFAULT_BG_RGB,
    }
}

fn blend_channel(fg: u8, bg: u8, alpha: u8) -> u8 {
    let a = u16::from(alpha);
    let inv = u16::from(ALPHA_OPAQUE) - a;
    ((u16::from(fg) * a + u16::from(bg) * inv + ALPHA_ROUNDING) / u16::from(ALPHA_OPAQUE)) as u8
}

/// Composite onto the theme background so letterboxed cell padding matches the
/// UI and opaque OSC 1337 images overwrite cells in place without an ECH erase
/// prefix, avoiding blank-row flashes during scroll.
fn composite_opaque(image: &DynamicImage, width: u32, height: u32, bg: [u8; 3]) -> RgbImage {
    let mut canvas = RgbImage::from_pixel(width, height, Rgb(bg));
    let rgba = image.to_rgba8();
    let copy_w = rgba.width().min(width);
    let copy_h = rgba.height().min(height);
    for y in 0..copy_h {
        for x in 0..copy_w {
            let [r, g, b, a] = rgba.get_pixel(x, y).0;
            let blended = match a {
                ALPHA_OPAQUE => [r, g, b],
                0 => bg,
                _ => [
                    blend_channel(r, bg[0], a),
                    blend_channel(g, bg[1], a),
                    blend_channel(b, bg[2], a),
                ],
            };
            canvas.put_pixel(x, y, Rgb(blended));
        }
    }
    canvas
}

fn encode_rgb_png(
    raw: &[u8],
    width: u32,
    height: u32,
    compression: CompressionType,
    filter: PngFilter,
) -> Result<Vec<u8>> {
    let mut png = Vec::new();
    PngEncoder::new_with_quality(&mut png, compression, filter).write_image(
        raw,
        width,
        height,
        ColorType::Rgb8.into(),
    )?;
    Ok(png)
}

fn encode_rgb_jpeg(raw: &[u8], width: u32, height: u32) -> Result<Vec<u8>> {
    let mut jpeg = Vec::new();
    for quality in ITERM2_JPEG_QUALITIES {
        jpeg.clear();
        JpegEncoder::new_with_quality(&mut jpeg, quality).write_image(
            raw,
            width,
            height,
            ColorType::Rgb8.into(),
        )?;
        if jpeg.len() <= MAX_ITERM2_IMAGE_BYTES {
            break;
        }
    }
    Ok(jpeg)
}

fn fit_canvas(image: DynamicImage, font: FontSize, max_width: u16) -> (u16, u16, RgbImage) {
    let font_w = u32::from(font.width.max(1));
    let font_h = u32::from(font.height.max(1));
    let max_cols = max_width.min(u16::MAX / font.width.max(1)).max(1);
    let max_rows = MAX_IMAGE_ROWS
        .min(KITTY_DIACRITICS.len() as u16)
        .min(u16::MAX / font.height.max(1))
        .max(1);
    let max_px_w = u32::from(max_cols) * font_w;
    let max_px_h = u32::from(max_rows) * font_h;

    let resized = if image.width() > max_px_w || image.height() > max_px_h {
        image.resize(max_px_w, max_px_h, FilterType::Triangle)
    } else {
        image
    };

    let cols = (resized.width().div_ceil(font_w) as u16).clamp(1, max_cols);
    let rows = (resized.height().div_ceil(font_h) as u16).clamp(1, max_rows);
    let canvas_w = u32::from(cols) * font_w;
    let canvas_h = u32::from(rows) * font_h;

    let canvas = composite_opaque(&resized, canvas_w, canvas_h, background_rgb());
    (cols, rows, canvas)
}

fn next_kitty_id() -> u32 {
    (NEXT_KITTY_ID.fetch_add(1, Ordering::Relaxed) % KITTY_MAX_ID) + 1
}

fn format_kitty_transmit(png: &[u8], id: u32, cols: u16, rows: u16) -> String {
    let chunks: Vec<&[u8]> = png.chunks(KITTY_CHUNK_BYTES).collect();
    let mut seq =
        String::with_capacity(png.len().div_ceil(3) * 4 + chunks.len() * KITTY_CHUNK_OVERHEAD);
    for (i, chunk) in chunks.iter().enumerate() {
        let more = u8::from(i + 1 < chunks.len());
        if i == 0 {
            let _ = write!(
                seq,
                "\x1b_Gq=2,i={id},a=T,U=1,f=100,c={cols},r={rows},t=d,m={more};"
            );
        } else {
            let _ = write!(seq, "\x1b_Gq=2,m={more};");
        }
        STANDARD.encode_string(chunk, &mut seq);
        seq.push_str("\x1b\\");
    }
    seq
}

fn encode_kitty_virtual(
    image: DynamicImage,
    font: FontSize,
    max_width: u16,
) -> Result<KittyVirtualImage> {
    let (cols, rows, canvas) = fit_canvas(image, font, max_width);
    let png = encode_rgb_png(
        canvas.as_raw(),
        canvas.width(),
        canvas.height(),
        CompressionType::Default,
        PngFilter::Adaptive,
    )?;
    let id = next_kitty_id();
    let [_, r, g, b] = id.to_be_bytes();
    let transmit = format_kitty_transmit(&png, id, cols, rows);
    Ok(KittyVirtualImage {
        width: cols,
        height: rows,
        fg: Color::Rgb(r, g, b),
        transmit: Mutex::new(Some(transmit)),
    })
}

/// Uses cell units (`width=cols;height=rows`), JPEG encoding, and DECSC/DECRC
/// cursor framing rather than ratatui-image's pixel units and tmux DCS wrapper:
/// under `tmux -CC`, tmux's `TIOCGWINSZ` reports default 16x32 metrics that
/// disagree with iTerm2's real font size, iTerm2 ignores `doNotMoveCursor=1`,
/// raw OSC 1337 passes through `%output` regardless of `allow-passthrough`,
/// and JPEG keeps payloads well below iTerm2's 1 MiB OSC truncation limit.
fn encode_iterm2(image: DynamicImage, font: FontSize, max_width: u16) -> Result<Iterm2Image> {
    let font_h = u32::from(font.height.max(1));
    let (cols, rows, canvas) = fit_canvas(image, font, max_width);
    let jpeg = encode_rgb_jpeg(canvas.as_raw(), canvas.width(), canvas.height())?;

    let mut cache = HashMap::new();
    cache.insert((0, rows), format_iterm2_sequence(&jpeg, cols, rows));

    Ok(Iterm2Image {
        width: cols,
        height: rows,
        font_h,
        canvas,
        cache: Mutex::new(cache),
    })
}

fn format_iterm2_sequence(data: &[u8], cols: u16, rows: u16) -> String {
    let mut seq = String::with_capacity(ITERM2_HEADER_SLACK + data.len().div_ceil(3) * 4);
    let _ = write!(
        seq,
        "{ITERM2_PREFIX}size={};width={cols};height={rows};preserveAspectRatio=0;doNotMoveCursor=1:",
        data.len(),
    );
    STANDARD.encode_string(data, &mut seq);
    seq.push_str(ITERM2_SUFFIX);
    seq
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use base64::{Engine, engine::general_purpose::STANDARD};
    use color_eyre::eyre::Result;
    use image::{DynamicImage, ImageFormat};
    use maki_providers::{IMAGE_PLACEHOLDER, ImageMediaType, ImageSource};
    use ratatui::buffer::Buffer;
    use ratatui::layout::{Rect, Size};
    use ratatui_image::{
        FontSize,
        picker::{Picker, ProtocolType},
    };
    use test_case::test_case;
    use tokio::sync::oneshot;

    use super::{
        FALLBACK_FONT_SIZE, FontTracker, ITERM2_PREFIX, ITERM2_SUFFIX, ImagePicker, ImageState,
        InlineImage, InlineProtocol, KITTY_DIACRITICS, KITTY_PLACEHOLDER, encode,
        font_size_from_window,
    };
    use crate::repaint::Dirty;

    const EXPECTED_IDLE: &str = "nothing to encode with, so the image must stay idle";
    const EXPECTED_PENDING: &str = "image should be pending after prepare";
    const HEIGHT_KEPT: &str = "a released image keeps its height so the scroll does not jump";
    const MALFORMED_IMAGE: &[u8] = b"not an image";
    const IMAGE_WIDTH: u16 = 4;
    const IMAGE_HEIGHT: u16 = 6;

    #[test_case(false; "valid_png")]
    #[test_case(true; "malformed_image")]
    fn decode_result_drives_the_state_machine(malformed: bool) -> Result<()> {
        let mut png = Cursor::new(Vec::new());
        DynamicImage::new_rgb8(IMAGE_WIDTH.into(), IMAGE_HEIGHT.into())
            .write_to(&mut png, ImageFormat::Png)?;
        let source = ImageSource::new(
            ImageMediaType::Png,
            STANDARD
                .encode(if malformed {
                    MALFORMED_IMAGE
                } else {
                    png.get_ref()
                })
                .into(),
        );
        #[allow(deprecated)]
        let mut raw_picker = Picker::from_fontsize(FontSize::new(1, 1));
        raw_picker.set_protocol_type(ProtocolType::Halfblocks);
        let picker = ImagePicker::from_ratatui(raw_picker);
        let mut image = InlineImage::new(source.clone(), Some(IMAGE_PLACEHOLDER));
        image.prepare(&picker, 0);
        assert!(
            matches!(image.state, ImageState::Idle { .. }),
            "{EXPECTED_IDLE}"
        );
        assert_eq!(image.height(), 1);
        image.prepare(&picker, IMAGE_WIDTH);
        assert!(
            matches!(image.state, ImageState::Pending { .. }),
            "{EXPECTED_PENDING}"
        );

        // Encode here and hand the answer over instead of waiting on the real
        // decode thread, which is how this test would start failing at 3am on a
        // loaded machine.
        let (tx, result) = oneshot::channel();
        assert!(tx.send(encode(&source, &picker, IMAGE_WIDTH)).is_ok());
        image.state = ImageState::Pending {
            width: IMAGE_WIDTH,
            height: 1,
            result,
        };
        assert_eq!(image.poll(), Dirty::YES);
        assert_eq!(image.poll(), Dirty::NO);
        if malformed {
            assert!(matches!(image.state, ImageState::Failed));
            assert_eq!(image.height(), 1);
            assert!(image.protocol(IMAGE_WIDTH).is_none());
            return Ok(());
        }
        assert_eq!(image.height(), IMAGE_HEIGHT);
        assert_eq!(
            image.protocol(IMAGE_WIDTH).map(|protocol| protocol.size()),
            Some(Size::new(IMAGE_WIDTH, IMAGE_HEIGHT))
        );
        image.release();
        assert_eq!(image.height(), IMAGE_HEIGHT, "{HEIGHT_KEPT}");
        assert!(image.protocol(IMAGE_WIDTH).is_none());
        image.prepare(&picker, IMAGE_WIDTH);
        assert!(
            matches!(image.state, ImageState::Pending { .. }),
            "{EXPECTED_PENDING}"
        );
        Ok(())
    }

    #[test_case(112, 52, 1792, 1664, FontSize::new(16, 32) ; "pixel_dimensions_divide_into_cell_metrics")]
    #[test_case(80, 24, 0, 0, FALLBACK_FONT_SIZE ; "zero_pixels_fall_back")]
    #[test_case(0, 0, 800, 600, FALLBACK_FONT_SIZE ; "zero_grid_falls_back")]
    fn window_metrics_resolve_font_size(
        columns: u16,
        rows: u16,
        width: u16,
        height: u16,
        expected: FontSize,
    ) {
        let actual = font_size_from_window(columns, rows, width, height);
        assert_eq!(
            (actual.width, actual.height),
            (expected.width, expected.height)
        );
    }

    #[test]
    fn font_tracker_flags_cell_metric_changes_and_ignores_same_metrics() {
        let tracker = FontTracker::new();
        assert!(!tracker.is_active());
        assert!(!tracker.changed(FontSize::new(16, 32)));

        tracker.record(FontSize::new(16, 32));
        assert!(tracker.is_active());
        assert!(!tracker.changed(FontSize::new(16, 32)));
        assert!(tracker.changed(FontSize::new(18, 36)));

        tracker.clear();
        assert!(!tracker.is_active());
        assert!(!tracker.changed(FontSize::new(18, 36)));
    }

    #[test_case(0, 2, ";width=4;height=2;preserveAspectRatio=0;doNotMoveCursor=1:" ; "unclipped_full_image")]
    #[test_case(1, 1, ";width=4;height=1;preserveAspectRatio=0;doNotMoveCursor=1:" ; "clipped_sub_image")]
    fn iterm2_uses_cell_units_and_cursor_framing(
        skip: u16,
        visible_rows: u16,
        expected_dims: &str,
    ) -> Result<()> {
        let mut png = Cursor::new(Vec::new());
        DynamicImage::new_rgb8(64, 64).write_to(&mut png, ImageFormat::Png)?;
        let source = ImageSource::new(
            ImageMediaType::Png,
            STANDARD.encode(png.into_inner()).into(),
        );
        #[allow(deprecated)]
        let mut raw_picker = Picker::from_fontsize(FontSize::new(16, 32));
        raw_picker.set_protocol_type(ProtocolType::Iterm2);
        let picker = ImagePicker::from_ratatui(raw_picker);
        let InlineProtocol::Iterm2(image) = encode(&source, &picker, 20)? else {
            panic!("expected Iterm2 protocol");
        };
        assert_eq!(image.size(), Size::new(4, 2));
        let seq = if skip == 0 && visible_rows == 2 {
            image.cache.lock().unwrap().get(&(0, 2)).unwrap().clone()
        } else {
            image.encode_slice(skip, visible_rows).unwrap()
        };
        assert!(seq.starts_with(ITERM2_PREFIX));
        assert!(seq.contains(expected_dims));
        assert!(!seq.contains("px"));
        assert!(!seq.contains("\x1bPtmux;"));
        assert!(seq.ends_with(ITERM2_SUFFIX));
        Ok(())
    }

    #[test]
    fn kitty_virtual_transmits_once_with_cell_dims_and_renders_placeholders() -> Result<()> {
        let mut png = Cursor::new(Vec::new());
        DynamicImage::new_rgb8(64, 64).write_to(&mut png, ImageFormat::Png)?;
        let source = ImageSource::new(
            ImageMediaType::Png,
            STANDARD.encode(png.into_inner()).into(),
        );
        let picker = ImagePicker::kitty_virtual(FontSize::new(16, 32));
        let InlineProtocol::KittyVirtual(image) = encode(&source, &picker, 20)? else {
            panic!("expected KittyVirtual protocol");
        };
        assert_eq!(image.size(), Size::new(4, 2));
        {
            let guard = image.transmit.lock().unwrap();
            let transmit = guard.as_deref().unwrap();
            assert!(transmit.starts_with("\x1b_Gq=2,i="));
            assert!(transmit.contains(",a=T,U=1,f=100,c=4,r=2,t=d,m="));
            assert!(transmit.ends_with("\x1b\\"));
        }

        let area = Rect::new(0, 0, 4, 2);
        let mut first = Buffer::empty(area);
        image.render(0, area, &mut first);
        assert!(image.transmit.lock().unwrap().is_none());
        assert!(first[(0, 0)].symbol().starts_with("\x1b_Gq=2,i="));
        assert!(first[(0, 0)].symbol().ends_with(&format!(
            "{KITTY_PLACEHOLDER}{}{}{}",
            KITTY_DIACRITICS[0], KITTY_DIACRITICS[0], KITTY_DIACRITICS[0]
        )));
        assert_eq!(first[(1, 0)].symbol(), KITTY_PLACEHOLDER.to_string());
        assert_eq!(
            first[(0, 1)].symbol(),
            format!(
                "{KITTY_PLACEHOLDER}{}{}{}",
                KITTY_DIACRITICS[1], KITTY_DIACRITICS[0], KITTY_DIACRITICS[0]
            )
        );

        let mut second = Buffer::empty(area);
        image.render(1, Rect::new(0, 0, 4, 1), &mut second);
        assert!(!second[(0, 0)].symbol().contains("\x1b_G"));
        assert_eq!(
            second[(0, 0)].symbol(),
            format!(
                "{KITTY_PLACEHOLDER}{}{}{}",
                KITTY_DIACRITICS[1], KITTY_DIACRITICS[0], KITTY_DIACRITICS[0]
            )
        );
        Ok(())
    }
}
