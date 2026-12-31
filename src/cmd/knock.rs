//! What both ends of the port agree on, `maki serve --listen` and the client of it.

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use sha2::{Digest as _, Sha256};

pub type Token = [u8; 16];
pub type Sha256Sum = [u8; 32];

/// What a person carries from the listener to a client. No `Debug` and no `Display`, so it ends
/// up in no log.
pub struct Secret {
    pub token: Token,
    /// The [`sum`] of the certificate, by which the client knows the listener.
    pub fingerprint: Sha256Sum,
}

impl Secret {
    pub fn encode(&self) -> String {
        encode([&self.token[..], &self.fingerprint[..]].concat())
    }

    /// `None` for anything but a whole secret. White space around it comes with a paste.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn decode(text: &str) -> Option<Self> {
        let bytes = URL_SAFE_NO_PAD.decode(text.trim()).ok()?;
        let (token, fingerprint) = bytes.split_first_chunk()?;
        Some(Self {
            token: *token,
            fingerprint: fingerprint.try_into().ok()?,
        })
    }
}

pub fn encode(bytes: impl AsRef<[u8]>) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}

pub fn sum(bytes: &[u8]) -> Sha256Sum {
    Sha256::digest(bytes).into()
}

#[cfg(test)]
mod tests {
    use test_case::test_case;

    use super::*;

    const TOKEN: Token = [7; 16];
    const FINGERPRINT: Sha256Sum = [255; 32];
    const ENCODED: &str = "BwcHBwcHBwcHBwcHBwcHB___________________________________________";
    const NOT_READ: &str = "a whole secret was not read";

    #[test_case(ENCODED ; "as_it_was_shown")]
    #[test_case(&format!(" {ENCODED}\n") ; "as_it_was_pasted")]
    fn a_secret_is_read_as_it_was_written(text: &str) {
        let secret = Secret {
            token: TOKEN,
            fingerprint: FINGERPRINT,
        };
        assert_eq!(secret.encode(), ENCODED);

        let read = Secret::decode(text).expect(NOT_READ);

        assert_eq!(read.token, TOKEN);
        assert_eq!(read.fingerprint, FINGERPRINT);
    }

    #[test_case("" ; "nothing")]
    #[test_case(&ENCODED[..60] ; "cut_short")]
    #[test_case(&format!("{ENCODED}BwcH") ; "too_long")]
    #[test_case(&ENCODED.replace('_', "/") ; "another_alphabet")]
    fn half_a_secret_is_none(text: &str) {
        assert!(Secret::decode(text).is_none());
    }
}
