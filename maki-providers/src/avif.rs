//! No provider takes AVIF, and the `image` crate only reads it through a C
//! library. So it is decoded here, and what goes into a message is a PNG.

use std::sync::Arc;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use heifer::Options;
use image::imageops::FilterType;
use image::{DynamicImage, RgbImage, RgbaImage};

use crate::image::{MAX_EDGE, MAX_PIXELS, encode};
use crate::types::{ImageMediaType, ImageSource};

const FILE_TYPE_BOX: [u8; 4] = *b"ftyp";
const BRANDS: [[u8; 4]; 2] = [*b"avif", *b"avis"];
const TOO_LARGE: &str = "image too large to decode";
const WRONG_SIZE: &str = "cannot decode: the pixels do not match the image size";

/// `image::guess_format` only knows `avif` as the first brand. It misses
/// animations (`avis`) and files that start with a generic brand like `mif1`.
pub fn is_avif(bytes: &[u8]) -> bool {
    let (words, _) = bytes.as_chunks();
    let [size, FILE_TYPE_BOX, ..] = words else {
        return false;
    };
    let box_words = u32::from_be_bytes(*size) as usize / size.len();
    words
        .iter()
        .take(box_words)
        .any(|word| BRANDS.contains(word))
}

/// Reads only the header.
pub fn dimensions(bytes: &[u8]) -> Result<(u32, u32), String> {
    let info = heifer::read_info(bytes).map_err(|e| format!("cannot read image header: {e}"))?;
    Ok((info.width, info.height))
}

/// Animations give their first frame. Without alpha the pixels are RGB, since
/// a needless channel makes the PNG bigger.
pub fn decode(bytes: &[u8]) -> Result<DynamicImage, String> {
    let (width, height) = dimensions(bytes)?;
    if u64::from(width) * u64::from(height) > MAX_PIXELS {
        return Err(format!("{TOO_LARGE} ({width}x{height})"));
    }
    // The cap goes to the decoder too: a cropped image shows a small size
    // over a coded picture that can be huge.
    let options = Options::new()
        .with_max_pixels(MAX_PIXELS)
        .with_fallback_to_coded_color(true);
    let img =
        heifer::decode_srgb_rgba8(bytes, &options).map_err(|e| format!("cannot decode: {e}"))?;
    let (width, height) = (img.width, img.height);
    if img.has_alpha {
        RgbaImage::from_raw(width, height, img.data).map(DynamicImage::ImageRgba8)
    } else {
        RgbImage::from_raw(width, height, img.into_rgb8()).map(DynamicImage::ImageRgb8)
    }
    .ok_or_else(|| WRONG_SIZE.to_owned())
}

/// Every request shrinks to [`MAX_EDGE`] anyway. Doing it here keeps the full
/// size PNG of a large photo, many times the AVIF, out of the session.
pub fn to_png(bytes: &[u8]) -> Result<ImageSource, String> {
    let mut img = decode(bytes)?;
    if img.width().max(img.height()) > MAX_EDGE {
        img = img.resize(MAX_EDGE, MAX_EDGE, FilterType::Triangle);
    }
    let png = encode(&img, ImageMediaType::Png)?;
    Ok(ImageSource::new(
        ImageMediaType::Png,
        Arc::from(STANDARD.encode(png)),
    ))
}

#[cfg(test)]
mod tests {
    use test_case::test_case;

    use super::*;

    /// 32x16 before its quarter turn: red, then transparent blue.
    const STILL: &[u8] = include_bytes!("../tests/fixtures/avif/still.avif");
    /// 3136x64, a red frame and a blue one.
    const ANIMATED: &[u8] = include_bytes!("../tests/fixtures/avif/animated.avif");
    /// 8192x8192 in under a kilobyte.
    const HUGE: &[u8] = include_bytes!("../tests/fixtures/avif/huge.avif");
    /// The same coded picture, showing 64x64 of it.
    const CROPPED: &[u8] = include_bytes!("../tests/fixtures/avif/cropped.avif");
    const HEIC_FILE_TYPE: &[u8] = b"\0\0\0\x18ftypheic\0\0\0\0mif1heic";
    const AVIF_BEHIND_THE_BOX: &[u8] = b"\0\0\0\x10ftypheic\0\0\0\0avif";
    const NOISE: u8 = 3;

    fn generic_brand() -> Vec<u8> {
        let mut bytes = STILL.to_vec();
        bytes[8..12].copy_from_slice(b"mif1");
        bytes
    }

    fn near(pixel: &[u8], expected: &[u8]) -> bool {
        pixel
            .iter()
            .zip(expected)
            .all(|(a, b)| a.abs_diff(*b) <= NOISE)
    }

    #[test_case(STILL, true ; "still")]
    #[test_case(ANIMATED, true ; "animated")]
    #[test_case(&generic_brand(), true ; "generic_major_brand")]
    #[test_case(HEIC_FILE_TYPE, false ; "heic")]
    #[test_case(AVIF_BEHIND_THE_BOX, false ; "brand_outside_the_box")]
    #[test_case(&STILL[..6], false ; "cut_in_the_box_header")]
    #[test_case(b"", false ; "empty")]
    fn is_avif_reads_every_brand(bytes: &[u8], expected: bool) {
        assert_eq!(is_avif(bytes), expected);
    }

    #[test]
    fn a_rotated_image_with_alpha_keeps_both() {
        let bytes = generic_brand();
        assert_eq!(dimensions(&bytes), Ok((16, 32)));
        let DynamicImage::ImageRgba8(img) = decode(&bytes).unwrap() else {
            panic!("alpha was lost");
        };
        assert_eq!(img.dimensions(), (16, 32));
        assert_eq!(img.get_pixel(0, 0)[3], 0);
        assert!(near(&img.get_pixel(0, 31).0, &[255, 0, 0, 255]));
    }

    #[test]
    fn an_animation_gives_its_first_frame_in_rgb() {
        let DynamicImage::ImageRgb8(img) = decode(ANIMATED).unwrap() else {
            panic!("no alpha, so no fourth channel");
        };
        assert!(near(&img.get_pixel(0, 0).0, &[255, 0, 0]));
    }

    #[test]
    fn to_png_shrinks_to_the_edge_providers_take() {
        let source = to_png(ANIMATED).unwrap();
        assert_eq!(source.media_type, ImageMediaType::Png);
        assert_eq!(crate::image::dimensions(&source), (MAX_EDGE, 32));
    }

    #[test]
    fn decode_refuses_a_pixel_bomb() {
        assert_eq!(dimensions(HUGE), Ok((8192, 8192)));
        let err = decode(HUGE).unwrap_err();
        assert!(err.starts_with(TOO_LARGE), "got: {err}");
    }

    #[test]
    fn decode_refuses_a_pixel_bomb_behind_a_crop() {
        assert_eq!(dimensions(CROPPED), Ok((64, 64)));
        assert!(decode(CROPPED).is_err());
    }

    #[test]
    fn every_truncation_is_an_error() {
        for len in 0..STILL.len() {
            assert!(decode(&STILL[..len]).is_err(), "cut at {len}");
        }
    }
}
