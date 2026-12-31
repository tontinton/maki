//! The kitty clipboard protocol (mode 5522) client. A terminal with the mode
//! set sends a paste as a listing of MIME types under a one-time password,
//! and the data follows once the program reads it back with that password.

use std::sync::Arc;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use maki_agent::{ImageMediaType, ImageSource};

use super::App;
use super::typeahead::Turn;
use crate::image::MAX_IMAGE_BYTES;
use crate::terminal;

const NO_USABLE_MIME: &str = "Paste failed: no supported MIME type";
pub(crate) const PASTE_REFUSED: &str = "Paste failed";

/// One OSC 5522 packet, parsed from the payload between `ESC ]` and the ST.
#[derive(Debug, PartialEq)]
pub enum PastePacket {
    /// `status=OK` carrying a password: a listing starts.
    ListingStart { password: String },
    /// `status=DATA` carrying a password: the MIME types the paste holds.
    ListingMimes(Vec<String>),
    /// `status=DONE` carrying a password: the listing is complete.
    ListingEnd,
    /// `status=OK` without a password: an answer starts.
    AnswerStart,
    /// `status=DATA` without a password: one chunk of a MIME type's data.
    AnswerChunk { mime: String, chunk: Vec<u8> },
    /// `status=DONE` without a password: the answer is complete.
    AnswerEnd,
    /// `status=<errno>`: the terminal refused a read.
    ReadError { code: String },
}

/// What the state machine asks the app to do after a packet.
pub(crate) enum Effect {
    None,
    /// Send this read request: the listing's password and the one MIME type chosen.
    Read {
        password: String,
        mime: String,
    },
    /// The listing offered nothing the model can take.
    Unsupported,
    /// The answer completed: the data by MIME type, in arrival order.
    Deliver(Vec<(String, Vec<u8>)>),
    /// The terminal refused a read: its errno, for the flash.
    Failed(String),
}

#[derive(Default)]
pub(crate) struct PasteEvents {
    state: State,
}

#[derive(Default)]
enum State {
    #[default]
    Idle,
    Listing {
        password: String,
        mimes: Vec<String>,
    },
    Reading {
        chunks: Vec<(String, Vec<u8>)>,
    },
}

/// Kitty's sentinel naming the MIME list itself in a listing packet.
const LISTING_MIME: &str = ".";

/// The one MIME type to read back, as kitty's client does: an image for a
/// model that sees them, in the codebase's priority order, else text.
fn choose(mimes: &[String], vision: bool) -> Option<String> {
    if vision {
        for media in ImageMediaType::ALL {
            if mimes.iter().any(|m| m == media.mime()) {
                return Some(media.mime().to_owned());
            }
        }
    }
    mimes
        .iter()
        .find(|m| m.as_str() == "text/plain")
        .or_else(|| mimes.iter().find(|m| m.starts_with("text/")))
        .cloned()
}

impl PasteEvents {
    /// Feeds one packet; `vision` decides whether image MIME types are wanted.
    pub(crate) fn handle(&mut self, packet: PastePacket, vision: bool) -> Effect {
        let (next, effect) = match (std::mem::take(&mut self.state), packet) {
            (State::Idle, PastePacket::ListingStart { password }) => (
                State::Listing {
                    password,
                    mimes: vec![],
                },
                Effect::None,
            ),
            (
                State::Listing {
                    password,
                    mut mimes,
                },
                PastePacket::ListingMimes(found),
            ) => {
                mimes.extend(found);
                (State::Listing { password, mimes }, Effect::None)
            }
            (State::Listing { password, mimes }, PastePacket::ListingEnd) => {
                match choose(&mimes, vision) {
                    Some(mime) => (
                        State::Reading { chunks: vec![] },
                        Effect::Read { password, mime },
                    ),
                    None => (State::Idle, Effect::Unsupported),
                }
            }
            (State::Reading { mut chunks }, PastePacket::AnswerChunk { mime, chunk }) => {
                match chunks.iter_mut().find(|(m, _)| *m == mime) {
                    Some((_, data)) => data.extend_from_slice(&chunk),
                    None => chunks.push((mime, chunk)),
                }
                (State::Reading { chunks }, Effect::None)
            }
            (State::Reading { chunks }, PastePacket::AnswerEnd) => {
                (State::Idle, Effect::Deliver(chunks))
            }
            // A new listing supersedes whatever is in flight.
            (_, PastePacket::ListingStart { password }) => (
                State::Listing {
                    password,
                    mimes: vec![],
                },
                Effect::None,
            ),
            // A refusal kills the read in flight; the machine goes back to idle.
            (_, PastePacket::ReadError { code }) => (State::Idle, Effect::Failed(code)),
            // Stray answer packets, after a focus switch say, are dropped.
            (state, _) => (state, Effect::None),
        };
        self.state = next;
        effect
    }
}

/// Parses one OSC payload into a packet; `None` for anything that is not a
/// well-formed 5522 read message.
pub fn parse_packet(payload: &str) -> Option<PastePacket> {
    let body = payload.strip_prefix("5522;")?;
    let (meta, data) = body
        .split_once(';')
        .map_or((body, None), |(meta, data)| (meta, Some(data)));
    let mut status = None;
    let mut password = None;
    let mut mime = None;
    for field in meta.split(':') {
        let Some((key, value)) = field.split_once('=') else {
            continue;
        };
        match key {
            "type" if value != "read" => return None,
            "status" => status = Some(value),
            "pw" => password = Some(value),
            "mime" => mime = Some(value),
            _ => {}
        }
    }
    match (status?, password) {
        ("OK", Some(password)) => Some(PastePacket::ListingStart {
            password: password.to_owned(),
        }),
        ("OK", None) => Some(PastePacket::AnswerStart),
        ("DATA", Some(_)) => {
            let mime = String::from_utf8(STANDARD.decode(mime?).ok()?).ok()?;
            if mime == LISTING_MIME {
                // Kitty's dot sentinel: the payload is the whitespace-separated list.
                let payload = data?;
                if payload.is_empty() {
                    return None;
                }
                let list = String::from_utf8(STANDARD.decode(payload).ok()?).ok()?;
                Some(PastePacket::ListingMimes(
                    list.split_whitespace().map(str::to_owned).collect(),
                ))
            } else {
                // The ancillary spec names each type in its own DATA packet.
                Some(PastePacket::ListingMimes(vec![mime]))
            }
        }
        ("DATA", None) => {
            let mime = String::from_utf8(STANDARD.decode(mime?).ok()?).ok()?;
            let chunk = STANDARD.decode(data?).ok()?;
            Some(PastePacket::AnswerChunk { mime, chunk })
        }
        ("DONE", Some(_)) => Some(PastePacket::ListingEnd),
        ("DONE", None) => Some(PastePacket::AnswerEnd),
        (code @ ("EPERM" | "EBUSY" | "ENOSYS"), _) => Some(PastePacket::ReadError {
            code: code.to_owned(),
        }),
        _ => None,
    }
}

impl App {
    pub(super) fn on_paste_packet(&mut self, packet: PastePacket, turn: &Turn) {
        // The hidden chat draft takes images only while it has the keyboard.
        let vision = self.state.model.supports_vision() && self.input_focused();
        match self.paste_events.handle(packet, vision) {
            Effect::None => {}
            Effect::Read { password, mime } => {
                terminal::write_paste_read(&password, &mime);
            }
            // Nothing usable in the listing: read the native clipboard instead,
            // like the regular paste key does.
            Effect::Unsupported if self.input_focused() && self.paste_rx.is_empty() => {
                self.start_clipboard_paste();
            }
            Effect::Unsupported => {}
            Effect::Failed(code) => {
                // The refusal is the status until the fallback read answers.
                if self.input_focused() && self.paste_rx.is_empty() {
                    self.spawn_clipboard_read();
                }
                self.status_bar.flash(format!("{PASTE_REFUSED}: {code}"));
            }
            Effect::Deliver(chunks) => self.deliver_paste(chunks, vision, turn),
        }
    }

    /// Lands a read answer like the native clipboard read does: an image for
    /// a vision model first, then text.
    fn deliver_paste(&mut self, chunks: Vec<(String, Vec<u8>)>, vision: bool, turn: &Turn) {
        if vision {
            for (mime, bytes) in &chunks {
                let Some(media_type) = ImageMediaType::from_mime(mime) else {
                    continue;
                };
                if bytes.len() > MAX_IMAGE_BYTES {
                    self.status_bar.flash(format!(
                        "Paste failed: image exceeds {MAX_IMAGE_BYTES} bytes"
                    ));
                    return;
                }
                let source = ImageSource::new(media_type, Arc::from(STANDARD.encode(bytes)));
                self.input_box.attach_image(source);
                self.status_bar.flash("Image attached".into());
                return;
            }
        }
        for (mime, bytes) in &chunks {
            if mime.starts_with("text/") {
                let text = String::from_utf8_lossy(bytes).into_owned();
                self.status_bar.clear_flash();
                self.route_text_paste(&text, turn);
                return;
            }
        }
        self.status_bar.flash(NO_USABLE_MIME.into());
    }
}

#[cfg(test)]
mod tests {
    use test_case::test_case;

    use super::*;

    const PW: &str = "cDW9kQ";
    const TEXT: &str = "text/plain";
    const PNG: &str = "image/png";
    const GIF: &str = "image/gif";

    fn b64(data: &str) -> String {
        STANDARD.encode(data)
    }

    #[test_case("5522;type=read:status=OK:pw=cDW9kQ" => Some(PastePacket::ListingStart { password: PW.into() }); "listing start")]
    #[test_case("5522;type=read:status=OK" => Some(PastePacket::AnswerStart); "answer start")]
    #[test_case("5522;type=read:status=DONE:pw=cDW9kQ" => Some(PastePacket::ListingEnd); "listing end")]
    #[test_case("5522;type=read:status=DONE" => Some(PastePacket::AnswerEnd); "answer end")]
    #[test_case("5522;type=write:status=OK" => None; "wrong type")]
    #[test_case("5522;type=read:status=EPERM" => Some(PastePacket::ReadError { code: "EPERM".into() }); "refused read")]
    #[test_case("5522;type=read:status=EAGAIN" => None; "unknown status is not a packet")]
    #[test_case("52;c;SGVsbG8=" => None; "not 5522")]
    #[test_case("5522;type=read:status=DATA:mime=!!!;AAAA" => None; "bad base64 mime")]
    fn parse_packet_shapes(payload: &str) -> Option<PastePacket> {
        parse_packet(payload)
    }

    #[test]
    fn parse_listing_mimes() {
        let list = b64("text/plain image/png\n");
        let payload = format!("5522;type=read:status=DATA:mime=Lg==:pw={PW};{list}");
        assert_eq!(
            parse_packet(&payload),
            Some(PastePacket::ListingMimes(vec![TEXT.into(), PNG.into()]))
        );
    }

    #[test]
    fn parse_answer_chunk() {
        let payload = format!(
            "5522;type=read:status=DATA:mime={};{}",
            b64(PNG),
            b64("raw")
        );
        assert_eq!(
            parse_packet(&payload),
            Some(PastePacket::AnswerChunk {
                mime: PNG.into(),
                chunk: b"raw".to_vec(),
            })
        );
    }

    #[test]
    fn parse_ancillary_listing_packet() {
        // The ancillary spec names each type in its own DATA packet.
        let payload = format!("5522;type=read:status=DATA:mime={}:pw={PW};", b64(PNG));
        assert_eq!(
            parse_packet(&payload),
            Some(PastePacket::ListingMimes(vec![PNG.into()]))
        );
    }

    #[test]
    fn parse_dot_listing_without_payload_is_ignored() {
        // "Lg==" is base64 of the "." sentinel; an empty payload names no types.
        let payload = format!("5522;type=read:status=DATA:mime=Lg==:pw={PW};");
        assert_eq!(parse_packet(&payload), None);
    }

    fn listing(password: &str, mimes: &[&str]) -> Vec<PastePacket> {
        vec![
            PastePacket::ListingStart {
                password: password.into(),
            },
            PastePacket::ListingMimes(mimes.iter().map(|m| (*m).into()).collect()),
            PastePacket::ListingEnd,
        ]
    }

    /// Runs a listing through the machine and returns the effect of its end.
    fn run_listing(
        events: &mut PasteEvents,
        password: &str,
        mimes: &[&str],
        vision: bool,
    ) -> Effect {
        let mut effect = Effect::None;
        for packet in listing(password, mimes) {
            effect = events.handle(packet, vision);
        }
        effect
    }

    #[test]
    fn read_flow_delivers_the_answer() {
        let mut events = PasteEvents::default();
        let effect = run_listing(&mut events, PW, &[TEXT], false);
        let Effect::Read { password, mime } = effect else {
            panic!("listing end should ask for a read");
        };
        assert_eq!(password, PW);
        assert_eq!(mime, TEXT);
        assert!(matches!(
            events.handle(PastePacket::AnswerStart, false),
            Effect::None
        ));
        for chunk in [b"hello ".as_slice(), b"world".as_slice()] {
            assert!(matches!(
                events.handle(
                    PastePacket::AnswerChunk {
                        mime: TEXT.into(),
                        chunk: chunk.to_vec(),
                    },
                    false,
                ),
                Effect::None
            ));
        }
        let Effect::Deliver(chunks) = events.handle(PastePacket::AnswerEnd, false) else {
            panic!("answer end should deliver");
        };
        assert_eq!(chunks, vec![(TEXT.to_owned(), b"hello world".to_vec())]);
    }

    #[test]
    fn read_request_names_one_mime() {
        let mut events = PasteEvents::default();
        let Effect::Read { mime, .. } = run_listing(&mut events, PW, &[PNG, TEXT], false) else {
            panic!("listing end should ask for a read");
        };
        assert_eq!(mime, TEXT, "no vision, no image read");

        let mut events = PasteEvents::default();
        let Effect::Read { mime, .. } = run_listing(&mut events, PW, &[PNG, TEXT], true) else {
            panic!("listing end should ask for a read");
        };
        assert_eq!(mime, PNG, "vision takes the image");
    }

    #[test]
    fn image_priority_follows_the_codebase_order() {
        let mut events = PasteEvents::default();
        let Effect::Read { mime, .. } = run_listing(&mut events, PW, &[GIF, PNG], true) else {
            panic!("listing end should ask for a read");
        };
        assert_eq!(mime, PNG);
    }

    #[test]
    fn unusable_listing_is_refused() {
        let mut events = PasteEvents::default();
        assert!(matches!(
            run_listing(&mut events, PW, &[PNG], false),
            Effect::Unsupported
        ));
        // And the machine is back to idle: a stray chunk changes nothing.
        assert!(matches!(
            events.handle(
                PastePacket::AnswerChunk {
                    mime: PNG.into(),
                    chunk: vec![],
                },
                false,
            ),
            Effect::None
        ));
    }

    #[test]
    fn a_refused_read_resets_the_machine() {
        let mut events = PasteEvents::default();
        let _ = run_listing(&mut events, PW, &[TEXT], false);
        let Effect::Failed(code) = events.handle(
            PastePacket::ReadError {
                code: "EPERM".into(),
            },
            false,
        ) else {
            panic!("the refusal should fail the read");
        };
        assert_eq!(code, "EPERM");
        let Effect::Read { password, .. } = run_listing(&mut events, "bmV3", &[TEXT], false) else {
            panic!("the machine should take a new listing after a refusal");
        };
        assert_eq!(password, "bmV3");
    }

    #[test]
    fn a_new_listing_supersedes_a_read_in_flight() {
        let mut events = PasteEvents::default();
        let _ = run_listing(&mut events, PW, &[TEXT], false);
        let _ = events.handle(
            PastePacket::AnswerChunk {
                mime: TEXT.into(),
                chunk: b"stale".to_vec(),
            },
            false,
        );
        let Effect::Read { password, .. } = run_listing(&mut events, "bmV3", &[TEXT], false) else {
            panic!("the new listing should ask for a read");
        };
        assert_eq!(password, "bmV3");
    }
}
