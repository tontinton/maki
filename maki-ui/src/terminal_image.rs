use std::fmt::Write as _;
use std::io::{Cursor, IsTerminal, stdout};
use std::num::NonZeroU16;
use std::sync::LazyLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::Sender;

use base64::{Engine, engine::general_purpose::STANDARD};
use color_eyre::eyre::{Result, ensure};
use image::codecs::png::PngEncoder;
use image::imageops::FilterType;
use image::{
    ColorType, DynamicImage, ImageDecoder, ImageEncoder, ImageReader, Limits, Rgb, RgbImage,
};
use maki_highlight::pool::{Job, job_thread};
use maki_providers::ImageSource;
use ratatui::buffer::{Buffer, CellDiffOption};
use ratatui::layout::{Rect, Size};
use ratatui::style::Color;
use ratatui_image::{FontSize, picker::Picker, sliced::SlicedProtocol};
use tokio::sync::oneshot::error::TryRecvError;
use tokio::sync::oneshot::{self, Receiver};

use crate::image::{MAX_IMAGE_BYTES, MAX_IMAGE_PIXELS};
use crate::repaint::Dirty;
use crate::terminal;
use crate::theme;

const MAX_IMAGE_ROWS: u16 = 20;
const FALLBACK_FONT_SIZE: FontSize = FontSize::new(10, 20);
const DECODE_THREAD: &str = "inline-image";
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
static GENERATION: AtomicU64 = AtomicU64::new(0);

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

#[derive(Clone)]
pub(crate) enum ImagePicker {
    Ratatui(Picker),
    TmuxControl(FontSize),
}

pub(crate) fn picker(inline_images: bool) -> Option<ImagePicker> {
    if !inline_images || !stdout().is_terminal() {
        return None;
    }
    let font = crossterm::terminal::window_size()
        .ok()
        .filter(|size| size.columns > 0 && size.rows > 0)
        .map(|size| FontSize::new(size.width / size.columns, size.height / size.rows))
        .filter(|font| font.width > 0 && font.height > 0)
        .unwrap_or(FALLBACK_FONT_SIZE);
    if terminal::tmux_control_mode() {
        return Some(ImagePicker::TmuxControl(font));
    }
    let protocol = terminal::caps().image_protocol?;
    #[allow(deprecated)]
    let mut picker = Picker::from_fontsize(font);
    picker.set_protocol_type(protocol);
    Some(ImagePicker::Ratatui(picker))
}

/// Pre-sliced 1-row lossless PNG OSC 1337 strips for `tmux -CC`, encoded on the
/// background decode thread so scrolling indexes pre-built rows in O(visible_rows)
/// with no UI-thread encoding and each strip stays well below iTerm2's 1 MiB OSC cap.
pub(crate) struct TmuxIterm2Image {
    width: u16,
    rows: Box<[String]>,
}

impl TmuxIterm2Image {
    pub(crate) fn size(&self) -> Size {
        Size::new(self.width, self.rows.len() as u16)
    }

    pub(crate) fn render(&self, skip: u16, area: Rect, buf: &mut Buffer) {
        if self.width == 0 || self.width > area.width || area.height == 0 {
            return;
        }
        // Anchor each row's OSC 1337 strip at the left cell and mark the rest
        // of the row `Skip` so ratatui does not overwrite the strip with spaces.
        for (offset, seq) in self
            .rows
            .iter()
            .skip(usize::from(skip))
            .take(usize::from(area.height))
            .enumerate()
        {
            let y = area.y + offset as u16;
            if let Some(cell) = buf.cell_mut((area.x, y)) {
                cell.set_symbol(seq)
                    .set_diff_option(CellDiffOption::ForcedWidth(NonZeroU16::MIN));
            }
            for x in (area.x + 1)..(area.x + self.width) {
                if let Some(cell) = buf.cell_mut((x, y)) {
                    cell.set_diff_option(CellDiffOption::Skip);
                }
            }
        }
    }
}

pub(crate) enum InlineProtocol {
    TmuxIterm2(TmuxIterm2Image),
    Ratatui(SlicedProtocol),
}

impl InlineProtocol {
    pub(crate) fn size(&self) -> Size {
        match self {
            Self::TmuxIterm2(image) => image.size(),
            Self::Ratatui(protocol) => protocol.size(),
        }
    }

    /// Only OSC 1337 protocols stamp `CellDiffOption::Skip` across covered
    /// cells, which punches holes in overlapping popups unless hidden. Kitty
    /// placeholders and halfblocks are ordinary buffer cells and stay visible.
    pub(crate) fn uses_skip_cells(&self) -> bool {
        matches!(
            self,
            Self::TmuxIterm2(_) | Self::Ratatui(SlicedProtocol::Sliced(_))
        )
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
    match picker {
        ImagePicker::TmuxControl(font) => Ok(InlineProtocol::TmuxIterm2(encode_tmux_iterm2(
            image, *font, width,
        )?)),
        ImagePicker::Ratatui(picker) => {
            let font = picker.font_size();
            let size = Size::new(
                width.min(u16::MAX / font.width),
                MAX_IMAGE_ROWS.min(u16::MAX / font.height),
            );
            Ok(InlineProtocol::Ratatui(SlicedProtocol::new(
                picker,
                image,
                Some(size),
            )?))
        }
    }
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
/// UI and opaque OSC 1337 strips overwrite cells in place without an ECH erase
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

/// Uses cell units (`width=cols;height=1`), raw OSC 1337, and DECSC/DECRC
/// cursor framing rather than ratatui-image's pixel units and tmux DCS wrapper:
/// under `tmux -CC`, tmux's `TIOCGWINSZ` reports default 16x32 metrics that
/// disagree with iTerm2's real font size, DCS `tmux;` wrappers corrupt iTerm2's
/// control-mode parser, and iTerm2 ignores `doNotMoveCursor=1`.
fn encode_tmux_iterm2(
    image: DynamicImage,
    font: FontSize,
    max_width: u16,
) -> Result<TmuxIterm2Image> {
    let font_w = u32::from(font.width.max(1));
    let font_h = u32::from(font.height.max(1));
    let max_cols = max_width.min(u16::MAX / font.width.max(1)).max(1);
    let max_rows = MAX_IMAGE_ROWS.min(u16::MAX / font.height.max(1)).max(1);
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

    let row_bytes = canvas_w as usize * RGB_BYTES_PER_PIXEL;
    let strip_bytes = font_h as usize * row_bytes;
    let raw = canvas.as_raw();
    let mut png = Vec::new();
    let mut strips = Vec::with_capacity(usize::from(rows));
    for row in 0..usize::from(rows) {
        png.clear();
        let slice = &raw[(row * strip_bytes)..((row + 1) * strip_bytes)];
        PngEncoder::new(&mut png).write_image(slice, canvas_w, font_h, ColorType::Rgb8.into())?;
        strips.push(format_iterm2_row(&png, cols));
    }

    Ok(TmuxIterm2Image {
        width: cols,
        rows: strips.into_boxed_slice(),
    })
}

fn format_iterm2_row(png: &[u8], cols: u16) -> String {
    let mut seq = String::with_capacity(ITERM2_HEADER_SLACK + png.len().div_ceil(3) * 4);
    let _ = write!(
        seq,
        "{ITERM2_PREFIX}size={};width={cols};height=1;preserveAspectRatio=0;doNotMoveCursor=1:",
        png.len(),
    );
    STANDARD.encode_string(png, &mut seq);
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
    use ratatui::layout::Size;
    use ratatui_image::{
        FontSize,
        picker::{Picker, ProtocolType},
    };
    use test_case::test_case;
    use tokio::sync::oneshot;

    use super::{
        ITERM2_PREFIX, ITERM2_SUFFIX, ImagePicker, ImageState, InlineImage, InlineProtocol, encode,
    };
    use crate::repaint::Dirty;

    const EXPECTED_IDLE: &str = "nothing to encode with, so the image must stay idle";
    const EXPECTED_PENDING: &str = "image should be pending after prepare";
    const HEIGHT_KEPT: &str = "a released image keeps its height so the scroll does not jump";
    const PNG_MAGIC_BASE64: &str = "iVBORw0KGgo";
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
        let picker = ImagePicker::Ratatui(raw_picker);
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

    #[test]
    fn tmux_iterm2_pre_slices_lossless_png_rows_with_cell_units_and_cursor_framing() -> Result<()> {
        let mut png = Cursor::new(Vec::new());
        DynamicImage::new_rgb8(64, 64).write_to(&mut png, ImageFormat::Png)?;
        let source = ImageSource::new(
            ImageMediaType::Png,
            STANDARD.encode(png.into_inner()).into(),
        );
        let picker = ImagePicker::TmuxControl(FontSize::new(16, 32));
        let InlineProtocol::TmuxIterm2(image) = encode(&source, &picker, 20)? else {
            panic!("expected TmuxIterm2 protocol");
        };
        assert_eq!(image.size(), Size::new(4, 2));
        assert_eq!(image.rows.len(), 2);
        for seq in &image.rows {
            assert!(seq.starts_with(ITERM2_PREFIX));
            assert!(seq.contains(";width=4;height=1;preserveAspectRatio=0;doNotMoveCursor=1:"));
            assert!(seq.contains(PNG_MAGIC_BASE64));
            assert!(!seq.contains("px"));
            assert!(!seq.contains("\x1bPtmux;"));
            assert!(seq.ends_with(ITERM2_SUFFIX));
        }
        Ok(())
    }
}
