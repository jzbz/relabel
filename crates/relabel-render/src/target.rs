//! Where the label is going, and the exact arithmetic for getting there.

use crate::error::RenderError;
use relabel_proto::PrintDirection;

/// Dots per millimetre, exactly.
///
/// A rational rather than a float because the conversion runs on every
/// geometry value and the two resolutions in the whole catalogue are exactly
/// 8 dots/mm at 203 dpi and 3000/254 at 300 dpi. `relabel-proto`'s own helper
/// uses a truncated decimal constant, which happens never to change an answer
/// for any model in the vendor table - but a document format should not depend
/// on a happens-never, so conversions in this crate go through here.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(try_from = "DpmmRaw")]
pub struct Dpmm {
    pub num: u32,
    pub den: u32,
}

/// The unvalidated shape as it appears in a file.
///
/// A pitch arrives from disk and can be anything a text editor or a truncated
/// write left behind. A zero denominator divides by zero on the first
/// millimetre readout, which is the most ordinary action an editor performs, so
/// it is refused at the boundary rather than trusted.
#[derive(serde::Deserialize)]
struct DpmmRaw {
    num: u32,
    den: u32,
}

/// No print head is anywhere near this many dots per millimetre; the bound
/// exists to keep the conversions' `i128` intermediates well within range.
pub const MAX_PITCH: u32 = 100_000;

impl TryFrom<DpmmRaw> for Dpmm {
    type Error = String;

    fn try_from(r: DpmmRaw) -> Result<Dpmm, String> {
        if r.num == 0 || r.den == 0 {
            return Err(format!(
                "dot pitch {}/{} is not a usable ratio: neither part may be zero",
                r.num, r.den
            ));
        }
        if r.num > MAX_PITCH || r.den > MAX_PITCH {
            return Err(format!("dot pitch {}/{} is out of range", r.num, r.den));
        }
        Ok(Dpmm {
            num: r.num,
            den: r.den,
        })
    }
}

impl Dpmm {
    pub const DPI_203: Dpmm = Dpmm { num: 8, den: 1 };
    pub const DPI_300: Dpmm = Dpmm {
        num: 3000,
        den: 254,
    };

    pub const fn for_dpi(dpi: u16) -> Dpmm {
        if dpi >= 300 {
            Dpmm::DPI_300
        } else {
            Dpmm::DPI_203
        }
    }

    /// Whether both ratio parts are within `1..=MAX_PITCH`, as deserialising
    /// requires.
    pub const fn is_valid(self) -> bool {
        self.num >= 1 && self.den >= 1 && self.num <= MAX_PITCH && self.den <= MAX_PITCH
    }

    /// Tenths of a millimetre to whole dots, rounding half away from zero.
    ///
    /// Tenths rather than millimetres because label dimensions are quoted in
    /// halves and tenths, and an integer input keeps the whole path exact.
    /// `i128` intermediates: 3000 times a length in tenths overflows `i32` at
    /// about 71 cm, which a continuous roll can exceed.
    pub fn dots_from_tenths_mm(self, tenths: i32) -> i32 {
        let n = i128::from(tenths) * i128::from(self.num);
        let d = i128::from(self.den) * 10;
        let r = if n >= 0 {
            (n + d / 2) / d
        } else {
            (n - d / 2) / d
        };
        r.clamp(i128::from(i32::MIN), i128::from(i32::MAX)) as i32
    }

    /// Whole dots back to tenths of a millimetre, for display only.
    pub fn tenths_mm_from_dots(self, dots: i32) -> i32 {
        let n = i128::from(dots) * i128::from(self.den) * 10;
        let d = i128::from(self.num);
        let r = if n >= 0 {
            (n + d / 2) / d
        } else {
            (n - d / 2) / d
        };
        r.clamp(i128::from(i32::MIN), i128::from(i32::MAX)) as i32
    }

    /// Millimetres, for a readout. Never for storage.
    pub fn mm_from_dots(self, dots: i32) -> f32 {
        f64::from(dots) as f32 * self.den as f32 / self.num as f32
    }
}

/// Maximum dot area accepted by [`Target::with_direction`] and
/// [`crate::canvas::Canvas::new`].
///
/// 16,777,216 dots (64 MiB RGBA pixmap plus 16 MiB zone plane) comfortably
/// covers a 108 mm-wide 300 dpi continuous roll over a metre long while
/// rejecting crafted 65535x65535 `.relabel` files before they allocate
/// gigabytes.
pub const MAX_TARGET_DOTS: u64 = 16_777_216;

/// Everything the rasteriser is allowed to know about the destination.
///
/// Sized in **canvas orientation**: the way the finished label reads, which is
/// how the operator lays it out. That is not the same as the way it goes down
/// the wire. A printer whose head lies along the short axis of the media - the
/// whole D11/D110/D101 family - takes a landscape strip whose *height* is the
/// head, and the encoder rotates it on the way out.
///
/// So `width_px` is not "the head" and `height_px` is not "the feed". Which is
/// which depends on the model's print direction, and
/// [`for_label`](Self::for_label) is the only thing that should be deciding it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Target {
    pub width_px: u16,
    pub height_px: u16,
    pub dpi: u16,
    /// Which canvas axis the print head lies along.
    ///
    /// The rasteriser needs this and cannot be given only the two sizes: a
    /// document places elements in feed and head coordinates, and which of
    /// those is horizontal depends entirely on the printer. Without it, every
    /// label drawn for a `Top` printer comes out transposed - and silently,
    /// because a transposed rectangle is still a rectangle.
    pub direction: PrintDirection,
}

impl Target {
    /// A target in canvas orientation, for a printer whose head lies along the
    /// canvas height - the D11/D110/D101 family and anything else that prints a
    /// landscape strip.
    pub fn new(width_px: u16, height_px: u16, dpi: u16) -> Result<Target, RenderError> {
        Target::with_direction(width_px, height_px, dpi, PrintDirection::Left)
    }

    pub fn with_direction(
        width_px: u16,
        height_px: u16,
        dpi: u16,
        direction: PrintDirection,
    ) -> Result<Target, RenderError> {
        if width_px == 0 || height_px == 0 {
            return Err(RenderError::EmptyTarget {
                w: width_px,
                h: height_px,
            });
        }
        if u64::from(width_px) * u64::from(height_px) > MAX_TARGET_DOTS {
            return Err(RenderError::TargetTooLarge {
                w: width_px,
                h: height_px,
                max_dots: MAX_TARGET_DOTS,
            });
        }
        Ok(Target {
            width_px,
            height_px,
            dpi,
            direction,
        })
    }

    /// Map a document coordinate onto the canvas.
    ///
    /// The single place the axis swap happens for drawing. Everything that puts
    /// ink down goes through here, so a `Top` printer cannot be transposed by
    /// one call site forgetting.
    pub fn place(&self, feed: i32, head: i32) -> (i32, i32) {
        match self.direction {
            // The head runs across the top, so a head coordinate is horizontal.
            PrintDirection::Top => (head, feed),
            // The label reads landscape, so a feed coordinate is horizontal.
            PrintDirection::Left => (feed, head),
        }
    }

    /// Map a document extent onto the canvas. Same swap as [`place`](Self::place).
    pub fn extent(&self, feed_len: i32, head_len: i32) -> (i32, i32) {
        self.place(feed_len, head_len)
    }

    /// The canvas for a label of `length_px` along the feed, on a print head of
    /// `head_px` dots, for a printer with the given direction.
    ///
    /// This is where the axis swap lives, once.
    pub fn for_label(
        head_px: u16,
        length_px: u16,
        dpi: u16,
        direction: PrintDirection,
    ) -> Result<Target, RenderError> {
        let (w, h) = match direction {
            // The head runs across the top of the canvas.
            PrintDirection::Top => (head_px, length_px),
            // The head runs down the side, so the label reads landscape.
            PrintDirection::Left => (length_px, head_px),
        };
        Target::with_direction(w, h, dpi, direction)
    }

    pub fn dpmm(&self) -> Dpmm {
        Dpmm::for_dpi(self.dpi)
    }

    /// Which axis will be handed to the print head once the encoder has
    /// rotated the plane.
    pub fn head_axis(&self) -> u16 {
        match self.direction {
            PrintDirection::Top => self.width_px,
            PrintDirection::Left => self.height_px,
        }
    }

    /// The other axis: how far the paper travels.
    pub fn feed_axis(&self) -> u16 {
        match self.direction {
            PrintDirection::Top => self.height_px,
            PrintDirection::Left => self.width_px,
        }
    }

    /// Check the canvas exactly matches a print head.
    ///
    /// Equality rather than a bound, and the reason is specific to the rotated
    /// case: the encoder rotates before sending, so a canvas *narrower* than
    /// the head does not print inset with even margins - the padding all ends
    /// up on one side and the label prints shifted. See
    /// [`RenderError::HeadAxisMismatch`].
    pub fn require_head(&self, printhead_px: u16) -> Result<(), RenderError> {
        let got = self.head_axis();
        if got != printhead_px {
            return Err(RenderError::HeadAxisMismatch {
                got,
                want: printhead_px,
            });
        }
        Ok(())
    }

    /// The label's extent along the feed, in tenths of a millimetre.
    pub fn feed_tenths_mm(&self) -> i32 {
        self.dpmm().tenths_mm_from_dots(i32::from(self.feed_axis()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_reference_label_is_exact_at_203_dpi() {
        let d = Dpmm::for_dpi(203);
        assert_eq!(d, Dpmm::DPI_203);
        assert_eq!(d.dots_from_tenths_mm(400), 320, "40 mm");
        assert_eq!(d.dots_from_tenths_mm(120), 96, "12 mm");
        assert_eq!(d.tenths_mm_from_dots(320), 400);
        assert_eq!(d.tenths_mm_from_dots(96), 120);
    }

    /// 300 dpi is where a float constant would start to drift, so the rational
    /// is checked against values computed by hand.
    #[test]
    fn three_hundred_dpi_is_exact_too() {
        let d = Dpmm::for_dpi(300);
        // 40 mm * 3000/254 = 472.44 -> 472
        assert_eq!(d.dots_from_tenths_mm(400), 472);
        // 50 mm -> 590.55 -> 591, which is the published B1 Pro head width.
        assert_eq!(d.dots_from_tenths_mm(500), 591);
        // 25.4 mm is exactly 300 dots, with no rounding at all.
        assert_eq!(d.dots_from_tenths_mm(254), 300);
    }

    #[test]
    fn rounding_is_half_away_from_zero_in_both_directions() {
        let d = Dpmm::DPI_203;
        assert_eq!(d.dots_from_tenths_mm(1), 1, "0.1 mm is 0.8 dots -> 1");
        assert_eq!(d.dots_from_tenths_mm(-1), -1);
        assert_eq!(d.dots_from_tenths_mm(0), 0);

        // True exact .5 ties (both even and odd quotients, positive and negative)
        // so half-to-even or floor rounding would fail.
        let half = Dpmm { num: 5, den: 1 };
        assert_eq!(half.dots_from_tenths_mm(1), 1, "0.5 -> 1");
        assert_eq!(half.dots_from_tenths_mm(-1), -1, "-0.5 -> -1");
        assert_eq!(half.dots_from_tenths_mm(3), 2, "1.5 -> 2");
        assert_eq!(half.dots_from_tenths_mm(-3), -2, "-1.5 -> -2");
        assert_eq!(half.dots_from_tenths_mm(5), 3, "2.5 -> 3");
        assert_eq!(half.dots_from_tenths_mm(-5), -3, "-2.5 -> -3");

        // Exact .5 ties in tenths_mm_from_dots at 203 dpi (8 dots/mm):
        // 2 dots = 2.5 tenths, 6 dots = 7.5 tenths.
        assert_eq!(d.tenths_mm_from_dots(2), 3, "2.5 -> 3");
        assert_eq!(d.tenths_mm_from_dots(-2), -3, "-2.5 -> -3");
        assert_eq!(d.tenths_mm_from_dots(6), 8, "7.5 -> 8");
        assert_eq!(d.tenths_mm_from_dots(-6), -8, "-7.5 -> -8");
    }

    /// A long continuous roll must not overflow the intermediate.
    #[test]
    fn a_metre_of_paper_does_not_overflow() {
        let d = Dpmm::DPI_300;
        assert_eq!(d.dots_from_tenths_mm(10_000), 11_811, "1 m at 300 dpi");
    }

    #[test]
    fn a_target_must_have_area() {
        assert!(Target::new(0, 320, 203).is_err());
        assert!(Target::new(96, 0, 203).is_err());
        assert!(Target::new(320, 96, 203).is_ok());
    }

    /// The axis swap, which is the whole reason `for_label` exists. A D110-class
    /// printer takes a landscape strip; a B1-class one does not.
    #[test]
    fn the_canvas_is_laid_out_the_way_the_label_reads() {
        let d110 = Target::for_label(96, 320, 203, PrintDirection::Left).unwrap();
        assert_eq!(
            (d110.width_px, d110.height_px),
            (320, 96),
            "landscape strip"
        );
        assert_eq!(d110.head_axis(), 96);
        assert_eq!(d110.feed_axis(), 320);

        let b1 = Target::for_label(384, 320, 203, PrintDirection::Top).unwrap();
        assert_eq!((b1.width_px, b1.height_px), (384, 320));
        assert_eq!(b1.head_axis(), 384);
    }

    /// A canvas that does not match the head does not print inset, it prints
    /// shifted, because the encoder rotates before sending.
    #[test]
    fn the_head_axis_must_match_exactly() {
        let t = Target::new(320, 92, 203).unwrap();
        assert_eq!(
            t.require_head(96),
            Err(RenderError::HeadAxisMismatch { got: 92, want: 96 })
        );
        let ok = Target::for_label(96, 320, 203, PrintDirection::Left).unwrap();
        assert!(ok.require_head(96).is_ok());
    }

    /// The swap that M4 was: a document coordinate is not a canvas coordinate.
    #[test]
    fn document_coordinates_are_mapped_through_the_direction() {
        let landscape = Target::for_label(96, 320, 203, PrintDirection::Left).unwrap();
        assert_eq!(landscape.place(10, 20), (10, 20), "feed is horizontal");

        let portrait = Target::for_label(384, 320, 203, PrintDirection::Top).unwrap();
        assert_eq!(portrait.place(10, 20), (20, 10), "head is horizontal");
        assert_eq!(portrait.extent(320, 384), (384, 320));
    }

    #[test]
    fn feed_length_is_reported_in_tenths_of_a_millimetre() {
        let t = Target::for_label(96, 320, 203, PrintDirection::Left).unwrap();
        assert_eq!(t.feed_tenths_mm(), 400, "40.0 mm");
    }

    #[test]
    fn dpmm_conversions_saturate_instead_of_wrapping_i32() {
        assert_eq!(Dpmm::DPI_300.dots_from_tenths_mm(i32::MAX), i32::MAX);
        assert_eq!(Dpmm::DPI_300.dots_from_tenths_mm(i32::MIN), i32::MIN);
        assert_eq!(Dpmm::DPI_203.tenths_mm_from_dots(i32::MAX), i32::MAX);
        assert_eq!(Dpmm::DPI_203.tenths_mm_from_dots(i32::MIN), i32::MIN);
        let tiny = Dpmm {
            num: 1,
            den: 100_000,
        };
        assert_eq!(tiny.tenths_mm_from_dots(3000), i32::MAX);
        assert_eq!(tiny.tenths_mm_from_dots(-3000), i32::MIN);
    }

    #[test]
    fn with_direction_rejects_targets_over_dot_area_cap() {
        assert!(Target::new(4096, 4096, 300).is_ok());
        assert_eq!(
            Target::new(65_535, 65_535, 203),
            Err(RenderError::TargetTooLarge {
                w: 65_535,
                h: 65_535,
                max_dots: MAX_TARGET_DOTS,
            })
        );
        assert_eq!(
            Target::with_direction(4097, 4096, 300, PrintDirection::Top),
            Err(RenderError::TargetTooLarge {
                w: 4097,
                h: 4096,
                max_dots: MAX_TARGET_DOTS,
            })
        );
    }
}
