use std::path::PathBuf;
use std::thread;

use crate::{clipboard, image};
use futures::FutureExt;
use futures::future::Shared;
use maki_agent::{ImageMediaType, ImageSource};
use tokio::sync::oneshot::{self, Receiver};
use tokio::task::spawn_blocking;

use crate::repaint::Dirty;

use super::{App, Msg};

const IMAGE_NOT_SUPPORTED_MSG: &str = "Model does not support image input";
pub(super) const READING_CLIPBOARD_MSG: &str = "Reading clipboard...";
const NO_TEXT_NO_VISION_MSG: &str =
    "clipboard has no text, and the model does not support image input";

#[derive(Clone)]
pub(crate) enum PastedContent {
    Image(ImageSource),
    Text(String),
}

/// Shared, as the next UI can fail to come up and leave all of it to the one behind that.
type Reading<T> = Shared<Receiver<T>>;

/// What is still read for the input box, as from a clipboard. The user may be in the next tab
/// by the time it is there.
#[derive(Clone, Default)]
pub(crate) struct Reads {
    pub(super) paste: Vec<Reading<Result<PastedContent, String>>>,
    pub(super) mouse_paste: Vec<Reading<Option<String>>>,
}

impl Reads {
    pub(super) fn join(&mut self, Self { paste, mouse_paste }: Self) {
        self.paste.extend(paste);
        self.mouse_paste.extend(mouse_paste);
    }
}

/// Tries an image first for a vision model, keeping its error if text fails too.
fn pick_paste(
    vision: bool,
    read_image: impl FnOnce() -> Result<ImageSource, String>,
    read_text: impl FnOnce() -> Option<String>,
) -> Result<PastedContent, String> {
    let image = if vision {
        read_image()
    } else {
        Err(NO_TEXT_NO_VISION_MSG.into())
    };
    image
        .map(PastedContent::Image)
        .or_else(|e| read_text().map(PastedContent::Text).ok_or(e))
}

/// Runs a blocking read on its own thread: a clipboard owner may be slow or
/// hung, and the UI thread must not wait on it, nor the blocking pool keep a
/// thread for a read that never returns.
pub(super) fn spawn_read<T: Send + 'static>(
    read: impl FnOnce() -> T + Send + 'static,
) -> Receiver<T> {
    let (tx, rx) = oneshot::channel();
    thread::spawn(move || {
        let _ = tx.send(read());
    });
    rx
}

/// A reader that died without an answer goes too, or a paste gated on the
/// list being empty would stay off for the rest of the session.
pub(super) fn take_ready<T: Clone>(readings: &mut Vec<Reading<T>>) -> Option<T> {
    let mut ready = None;
    readings.retain_mut(|reading| {
        if ready.is_some() {
            return true;
        }
        match reading.now_or_never() {
            Some(read) => {
                ready = read.ok();
                false
            }
            None => true,
        }
    });
    ready
}

impl App {
    pub(super) fn start_file_image_paste(&mut self, path: PathBuf, media_type: ImageMediaType) {
        if !self.state.model.supports_vision() {
            self.status_bar.flash(IMAGE_NOT_SUPPORTED_MSG.into());
            return;
        }
        self.status_bar
            .flash(format!("Reading {}...", path.display()));
        let (tx, rx) = oneshot::channel();
        spawn_blocking(move || {
            let _ = tx.send(image::load_file_image(&path, media_type).map(PastedContent::Image));
        });
        self.reads.paste.push(rx.shared());
    }

    /// We only get `Ctrl+V` or an empty paste when the terminal could not
    /// paste for us, so we read the clipboard ourselves.
    pub(super) fn start_clipboard_paste(&mut self) {
        let vision = self.state.model.supports_vision();
        let reading = spawn_read(move || {
            pick_paste(vision, image::load_clipboard_image, clipboard::read_text)
        });
        self.reads.paste.push(reading.shared());
        self.status_bar.flash(READING_CLIPBOARD_MSG.into());
    }

    pub fn poll_paste(&mut self) -> Dirty {
        let mut dirty = Dirty::NO;
        while let Some(result) = take_ready(&mut self.reads.paste) {
            dirty = Dirty::YES;
            match result {
                Ok(PastedContent::Text(text)) => {
                    self.status_bar.clear_flash();
                    let actions = self.update(Msg::Paste(text));
                    self.pending_actions.extend(actions);
                }
                Ok(PastedContent::Image(source)) => {
                    if !self.state.model.supports_vision() {
                        self.status_bar.flash(IMAGE_NOT_SUPPORTED_MSG.into());
                    } else {
                        self.input_box.attach_image(source);
                        self.typed_on();
                        self.status_bar.flash("Image attached".into());
                    }
                }
                Err(e) => self.status_bar.flash(format!("Paste failed: {e}")),
            }
        }
        dirty
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use test_case::test_case;

    use super::*;

    const IMAGE_ERR: &str = "no image";
    const TEXT: &str = "copied";

    #[derive(Debug, PartialEq)]
    enum Pasted {
        Image,
        Text,
        Error(String),
    }

    #[test_case(true,  true,  true  => Pasted::Image                              ; "vision_prefers_image")]
    #[test_case(true,  false, true  => Pasted::Text                               ; "vision_falls_back_to_text")]
    #[test_case(true,  false, false => Pasted::Error(IMAGE_ERR.into())            ; "vision_keeps_image_error")]
    #[test_case(false, true,  true  => Pasted::Text                               ; "text_model_takes_text")]
    #[test_case(false, true,  false => Pasted::Error(NO_TEXT_NO_VISION_MSG.into()) ; "text_model_says_why_image_failed")]
    fn pick_paste_falls_back(vision: bool, has_image: bool, has_text: bool) -> Pasted {
        let read_image = || {
            if has_image {
                Ok(ImageSource::new(ImageMediaType::Png, Arc::from("")))
            } else {
                Err(IMAGE_ERR.into())
            }
        };
        let read_text = || has_text.then(|| TEXT.into());
        match pick_paste(vision, read_image, read_text) {
            Ok(PastedContent::Image(_)) => Pasted::Image,
            Ok(PastedContent::Text(_)) => Pasted::Text,
            Err(e) => Pasted::Error(e),
        }
    }

    #[test]
    fn take_ready_drops_a_reader_that_died() {
        let (_, died) = oneshot::channel();
        let (answer, answered) = oneshot::channel();
        let (_reading, pending) = oneshot::channel();
        answer.send(TEXT).unwrap();
        let mut readings = Vec::from([died, answered, pending].map(Receiver::shared));

        assert_eq!(take_ready(&mut readings), Some(TEXT));
        assert_eq!(take_ready(&mut readings), None);
        assert_eq!(readings.len(), 1);
    }
}
