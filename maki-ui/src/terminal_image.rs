use std::io::{Cursor, IsTerminal, stdout};
use std::sync::LazyLock;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::Sender;

use base64::{Engine, engine::general_purpose::STANDARD};
use color_eyre::eyre::{Result, ensure};
use image::{DynamicImage, ImageDecoder, ImageReader, Limits};
use maki_highlight::pool::{Job, job_thread};
use maki_providers::ImageSource;
use ratatui::layout::Size;
use ratatui_image::{FontSize, picker::Picker, sliced::SlicedProtocol};
use tokio::sync::oneshot::error::TryRecvError;
use tokio::sync::oneshot::{self, Receiver};

use crate::image::{MAX_IMAGE_BYTES, MAX_IMAGE_PIXELS};
use crate::repaint::Dirty;
use crate::terminal;

const MAX_IMAGE_ROWS: u16 = 20;
const FALLBACK_FONT_SIZE: FontSize = FontSize::new(10, 20);
const DECODE_THREAD: &str = "inline-image";
const NO_TRACKED_FONT: u32 = 0;
static GENERATION: AtomicU64 = AtomicU64::new(0);
static LAST_FONT_SIZE: FontTracker = FontTracker::new();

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

pub(crate) fn picker(inline_images: bool) -> Option<Picker> {
    if !inline_images || !stdout().is_terminal() {
        LAST_FONT_SIZE.clear();
        return None;
    }
    let Some(protocol) = terminal::caps().image_protocol else {
        LAST_FONT_SIZE.clear();
        return None;
    };
    let font = current_font_size();
    LAST_FONT_SIZE.record(font);
    #[allow(deprecated)]
    let mut picker = Picker::from_fontsize(font);
    picker.set_protocol_type(protocol);
    Some(picker)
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

enum ImageState {
    Idle {
        height: u16,
    },
    Pending {
        width: u16,
        height: u16,
        result: Receiver<Result<SlicedProtocol>>,
    },
    Ready {
        width: u16,
        protocol: SlicedProtocol,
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

    pub fn prepare(&mut self, picker: &Picker, width: u16) {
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

    pub fn protocol(&self, width: u16) -> Option<&SlicedProtocol> {
        match &self.state {
            ImageState::Ready {
                width: encoded_width,
                protocol,
            } if *encoded_width == width => Some(protocol),
            _ => None,
        }
    }
}

fn encode(source: &ImageSource, picker: &Picker, width: u16) -> Result<SlicedProtocol> {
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
    let font = picker.font_size();
    let size = Size::new(
        width.min(u16::MAX / font.width),
        MAX_IMAGE_ROWS.min(u16::MAX / font.height),
    );
    Ok(SlicedProtocol::new(picker, image, Some(size))?)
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
        FALLBACK_FONT_SIZE, FontTracker, ImageState, InlineImage, encode, font_size_from_window,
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
        let mut picker = Picker::from_fontsize(FontSize::new(1, 1));
        picker.set_protocol_type(ProtocolType::Halfblocks);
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

    impl InlineImage {
        pub(crate) fn new_prepared(
            source: ImageSource,
            picker: &Picker,
            width: u16,
        ) -> Result<Self> {
            let protocol = encode(&source, picker, width)?;
            Ok(Self {
                source,
                state: ImageState::Ready { width, protocol },
                fallback: None,
            })
        }
    }
}
