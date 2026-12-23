//! One small picture per title on a single JPEG, so a page can draw thousands
//! of transfers with one request instead of one per poster.
use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use image::{ImageReader, Limits, RgbImage};
use monarr_core::{MonarrError, Result};
use std::io::Cursor;

pub const TILE_WIDTH: u32 = 64;
pub const TILE_HEIGHT: u32 = 96;
/// Browsers refuse very large pictures. Titles past this have no small poster.
pub const MAX_TILES: usize = 6_000;
/// Change this when the tile size or encoding changes, so old files are not reused.
pub const SHEET_VERSION: &str = "1";

const TILE_QUALITY: u8 = 88;
const SHEET_QUALITY: u8 = 78;
/// What shows for a title whose poster could not be read.
const BLANK: [u8; 3] = [84, 84, 84];

fn unreadable(e: impl std::fmt::Display) -> MonarrError {
    MonarrError::Parse(format!("poster could not be read: {e}"))
}

fn decode(bytes: &[u8]) -> Result<RgbImage> {
    let mut reader = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(unreadable)?;
    let mut limits = Limits::default();
    limits.max_image_width = Some(4_000);
    limits.max_image_height = Some(6_000);
    limits.max_alloc = Some(96 * 1024 * 1024);
    reader.limits(limits);
    Ok(reader.decode().map_err(unreadable)?.into_rgb8())
}

fn encode(image: &RgbImage, quality: u8) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    JpegEncoder::new_with_quality(&mut out, quality)
        .encode_image(image)
        .map_err(|e| MonarrError::Internal(format!("poster sheet: {e}")))?;
    Ok(out)
}

/// Shrink a poster to one tile. Crop what does not fit a 2:3 frame.
pub fn tile(poster: &[u8]) -> Result<Vec<u8>> {
    let small = image::DynamicImage::ImageRgb8(decode(poster)?)
        .resize_to_fill(TILE_WIDTH, TILE_HEIGHT, FilterType::Triangle)
        .into_rgb8();
    encode(&small, TILE_QUALITY)
}

/// A near-square sheet keeps both sides within what browsers accept.
pub fn columns(titles: usize) -> usize {
    let mut n = 1;
    while n * n * 2 < titles.min(MAX_TILES) * 3 {
        n += 1;
    }
    n
}

/// Lay the tiles out left to right, then down, in the order given.
pub fn assemble(tiles: &[Option<Vec<u8>>]) -> Result<Vec<u8>> {
    let tiles = &tiles[..tiles.len().min(MAX_TILES)];
    let across = columns(tiles.len());
    let down = tiles.len().div_ceil(across).max(1);
    let size = |n: usize, tile: u32| {
        u32::try_from(n)
            .ok()
            .and_then(|n| n.checked_mul(tile))
            .ok_or_else(|| MonarrError::Internal("poster sheet is too large".into()))
    };
    let mut sheet = RgbImage::from_pixel(
        size(across, TILE_WIDTH)?,
        size(down, TILE_HEIGHT)?,
        image::Rgb(BLANK),
    );
    for (n, tile) in tiles.iter().enumerate() {
        // One damaged tile must not cost every other title its picture.
        let Some(Ok(picture)) = tile.as_deref().map(decode) else {
            continue;
        };
        let x = i64::from(size(n % across, TILE_WIDTH)?);
        let y = i64::from(size(n / across, TILE_HEIGHT)?);
        image::imageops::replace(&mut sheet, &picture, x, y);
    }
    encode(&sheet, SHEET_QUALITY)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn poster(width: u32, height: u32, color: [u8; 3]) -> Vec<u8> {
        encode(
            &RgbImage::from_pixel(width, height, image::Rgb(color)),
            TILE_QUALITY,
        )
        .unwrap()
    }

    fn close(a: &image::Rgb<u8>, b: [u8; 3]) -> bool {
        a.0.iter().zip(b).all(|(a, b)| a.abs_diff(b) < 12)
    }

    #[test]
    fn sheet_keeps_each_title_in_its_place_and_survives_a_bad_poster() {
        let red = tile(&poster(500, 750, [200, 30, 30])).unwrap();
        // A wide picture is cropped, not squashed.
        let blue = tile(&poster(900, 300, [30, 30, 200])).unwrap();
        let sheet =
            assemble(&[Some(red), None, Some(b"not a picture".to_vec()), Some(blue)]).unwrap();
        let image = decode(&sheet).unwrap();
        let across = columns(4);
        assert_eq!(across, 3);
        assert_eq!(image.dimensions(), (3 * TILE_WIDTH, 2 * TILE_HEIGHT));
        let middle = |n: usize| {
            let (x, y) = ((n % across) as u32, (n / across) as u32);
            *image.get_pixel(
                x * TILE_WIDTH + TILE_WIDTH / 2,
                y * TILE_HEIGHT + TILE_HEIGHT / 2,
            )
        };
        assert!(close(&middle(0), [200, 30, 30]));
        assert!(close(&middle(1), BLANK));
        assert!(close(&middle(2), BLANK));
        assert!(close(&middle(3), [30, 30, 200]));
    }

    #[test]
    fn sheet_size_stays_within_browser_limits() {
        assert_eq!(columns(0), 1);
        assert!(assemble(&[]).is_ok());
        for titles in [1, 40, 1_100, MAX_TILES, 90_000] {
            let across = columns(titles);
            let down = titles.min(MAX_TILES).div_ceil(across);
            assert!(across as u32 * TILE_WIDTH <= 8_192, "{titles} across");
            assert!(down as u32 * TILE_HEIGHT <= 8_192, "{titles} down");
        }
    }

    #[test]
    fn unreadable_posters_are_errors() {
        assert!(tile(b"").is_err());
        assert!(tile(b"<svg></svg>").is_err());
    }
}
