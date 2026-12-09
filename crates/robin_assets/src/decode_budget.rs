//! One decode budget for every picture path.
//!
//! Decoders size their pixel buffers from header-controlled dimensions, so the
//! product is attacker-chosen until it is checked. Every picture decoder asks
//! [`decode_budget`] for a [`PixelBudget`] before it allocates: the pixel count
//! and the byte length of the decoder's [`DecodeFormat`] are both checked, and
//! the pixel count is bounded by the same [`SPRITE_PIXEL_LIMIT`] the sprite
//! decoders enforce, so a picture and a sprite cannot disagree about what is
//! too large.

use std::fmt;

use crate::packed_sprite::SPRITE_PIXEL_LIMIT;

/// The pixel layout a decoder materializes; one pixel occupies
/// [`Self::bytes_per_pixel`] bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecodeFormat {
    /// One 8-bit channel: an AV1 plane (alpha is 4:0:0).
    Gray8,
    /// 16-bit RGB565: the engine's picture format.
    Rgb565,
    /// 8-bit RGB: the JPEG XL terrain buffer.
    Rgb8,
    /// 8-bit RGBA: AVIF output and keyed interface pictures.
    Rgba8,
}

impl DecodeFormat {
    /// Bytes one pixel of this format occupies.
    pub const fn bytes_per_pixel(self) -> usize {
        match self {
            Self::Gray8 => 1,
            Self::Rgb565 => 2,
            Self::Rgb8 => 3,
            Self::Rgba8 => 4,
        }
    }
}

/// A checked decode allocation: `width` x `height` pixels in one format.
///
/// Only [`decode_budget`] builds one, and only after both products were
/// checked, so a decoder can allocate [`Self::bytes`] directly.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PixelBudget {
    width: usize,
    height: usize,
    format: DecodeFormat,
    pixels: usize,
    bytes: usize,
}

impl PixelBudget {
    /// Width in pixels.
    pub const fn width(self) -> usize {
        self.width
    }

    /// Height in pixels.
    pub const fn height(self) -> usize {
        self.height
    }

    /// Pixel layout this budget was checked for.
    pub const fn format(self) -> DecodeFormat {
        self.format
    }

    /// Checked pixel count.
    pub const fn pixels(self) -> usize {
        self.pixels
    }

    /// Checked byte length of the decoded buffer.
    pub const fn bytes(self) -> usize {
        self.bytes
    }
}

/// Why a decode was refused before any buffer was sized.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecodeBudgetError {
    /// A zero dimension cannot describe an image.
    ZeroDimension { width: usize, height: usize },
    /// A dimension product does not fit in `usize`.
    Overflow { width: usize, height: usize },
    /// The pixel count is over the shared sprite limit.
    OverLimit {
        width: usize,
        height: usize,
        limit: usize,
    },
}

impl fmt::Display for DecodeBudgetError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ZeroDimension { width, height } => {
                write!(formatter, "decode budget: zero dimension {width}x{height}")
            }
            Self::Overflow { width, height } => {
                write!(formatter, "decode budget: {width}x{height} overflows usize")
            }
            Self::OverLimit {
                width,
                height,
                limit,
            } => write!(
                formatter,
                "decode budget: {width}x{height} exceeds the {limit} pixel decode limit"
            ),
        }
    }
}

impl std::error::Error for DecodeBudgetError {}

/// The one decode budget: the checked pixel and byte sizes of a `width` x
/// `height` image in `format`, or the reason it may not be decoded.
pub fn decode_budget(
    format: DecodeFormat,
    width: usize,
    height: usize,
) -> Result<PixelBudget, DecodeBudgetError> {
    if width == 0 || height == 0 {
        return Err(DecodeBudgetError::ZeroDimension { width, height });
    }
    let pixels = width
        .checked_mul(height)
        .ok_or(DecodeBudgetError::Overflow { width, height })?;
    if pixels > SPRITE_PIXEL_LIMIT {
        return Err(DecodeBudgetError::OverLimit {
            width,
            height,
            limit: SPRITE_PIXEL_LIMIT,
        });
    }
    let bytes = pixels
        .checked_mul(format.bytes_per_pixel())
        .ok_or(DecodeBudgetError::Overflow { width, height })?;
    Ok(PixelBudget {
        width,
        height,
        format,
        pixels,
        bytes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const FORMATS: [DecodeFormat; 4] = [
        DecodeFormat::Gray8,
        DecodeFormat::Rgb565,
        DecodeFormat::Rgb8,
        DecodeFormat::Rgba8,
    ];

    #[test]
    fn accepted_dimensions_report_checked_pixel_and_byte_counts() {
        for (format, width, height, bytes) in [
            (DecodeFormat::Gray8, 1, 1, 1),
            (DecodeFormat::Rgb565, 1, 1, 2),
            (DecodeFormat::Rgb8, 1, 1, 3),
            (DecodeFormat::Rgba8, 1, 1, 4),
            (DecodeFormat::Rgba8, 8, 4, 128),
            (DecodeFormat::Rgb565, 2508, 2508, 2508 * 2508 * 2),
        ] {
            let budget = decode_budget(format, width, height).unwrap();
            assert_eq!(
                (budget.width(), budget.height(), budget.format()),
                (width, height, format)
            );
            assert_eq!(budget.pixels(), width * height);
            assert_eq!(budget.bytes(), bytes, "{format:?} {width}x{height}");
        }
    }

    #[test]
    fn every_format_is_capped_at_the_shared_pixel_limit() {
        for format in FORMATS {
            let at_limit = decode_budget(format, SPRITE_PIXEL_LIMIT, 1).unwrap();
            assert_eq!(at_limit.pixels(), SPRITE_PIXEL_LIMIT);
            assert_eq!(
                at_limit.bytes(),
                SPRITE_PIXEL_LIMIT * format.bytes_per_pixel()
            );
            let over = decode_budget(format, SPRITE_PIXEL_LIMIT + 1, 1).unwrap_err();
            assert!(
                matches!(over, DecodeBudgetError::OverLimit { limit, .. } if limit == SPRITE_PIXEL_LIMIT),
                "{format:?}: {over}"
            );
            // The limit applies to the product, not to one side.
            assert!(decode_budget(format, SPRITE_PIXEL_LIMIT / 2, 2).is_ok());
            assert!(decode_budget(format, SPRITE_PIXEL_LIMIT / 2 + 1, 2).is_err());
        }
    }

    #[test]
    fn overflow_dimensions_are_refused() {
        for (width, height) in [
            (usize::MAX, 2),
            (2, usize::MAX),
            (usize::MAX, usize::MAX),
            (1 << (usize::BITS - 1), 2),
        ] {
            let error = decode_budget(DecodeFormat::Rgba8, width, height).unwrap_err();
            assert!(
                matches!(error, DecodeBudgetError::Overflow { .. }),
                "{width}x{height}: {error}"
            );
        }
    }

    #[test]
    fn zero_dimensions_are_refused() {
        for (width, height) in [(0, 0), (0, 1), (1, 0)] {
            let error = decode_budget(DecodeFormat::Rgb565, width, height).unwrap_err();
            assert!(
                matches!(error, DecodeBudgetError::ZeroDimension { .. }),
                "{width}x{height}: {error}"
            );
        }
    }
}
