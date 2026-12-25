//! Label and media properties: die-cut shape, cable-flag tail, fold crease,
//! repeat mode, unprintable insets, and hidden elements.
//!
//! Pure formatting and validation with no toolkit types, so every rule is
//! reached by an ordinary unit test.

use crate::fresh;
use relabel_render::document::{
    Axis, CsvFile, DataBinding, Fold, Insets, KnownBinding, KnownShape, Label, Media, MediaShape,
    Repeat, Tail,
};

/// Flat form state exchanged with `MediaPane`.
///
/// Mode integers use `-1` when the document carries an unknown value from a
/// later version of relabel so it is preserved verbatim unless the operator
/// explicitly picks a known option.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaForm {
    pub summary: String,
    /// `0` = Rect, `1` = RoundedRect, `2` = Circle, `-1` = Unknown (preserved).
    pub shape_kind: i32,
    pub shape_radius: String,
    /// `0` = None, `1` = Start, `2` = End.
    pub tail_mode: i32,
    pub tail_len: String,
    /// `0` = Feed, `1` = Head, `-1` = Unknown (preserved).
    pub tail_axis: i32,
    /// Empty string means no fold.
    pub fold_at: String,
    pub fold_parts: String,
    /// `0` = Feed, `1` = Head, `-1` = Unknown (preserved).
    pub fold_axis: i32,
    /// `0` = None, `1` = Copy, `2` = Flip, `-1` = Unknown (preserved).
    pub repeat_mode: i32,
    pub inset_feed_start: String,
    pub inset_feed_end: String,
    pub inset_head_start: String,
    pub inset_head_end: String,
    /// CSV filename bound to this label (empty = none).
    pub csv_path: String,
    pub hidden_summary: String,
    pub hidden_count: i32,
}

/// Build the initial form values from `label` and its hidden element count.
pub fn from_label(label: &Label, hidden_count: usize) -> MediaForm {
    let c = &label.canvas;
    let m = &label.media;
    let model = label
        .meta
        .authored_for
        .as_ref()
        .and_then(|a| a.model.as_deref())
        .unwrap_or("unspecified printer");
    let summary = format!(
        "{} \u{d7} {} mm ({} \u{d7} {} dots) for {model}",
        fresh::mm(m.feed_tenths_mm),
        fresh::mm(m.head_tenths_mm),
        c.feed,
        c.head,
    );
    let (shape_kind, shape_radius) = match &m.shape {
        MediaShape::Known(KnownShape::Rect) => (0, "8".into()),
        MediaShape::Known(KnownShape::RoundedRect { radius }) => (1, radius.to_string()),
        MediaShape::Known(KnownShape::Circle) => (2, "8".into()),
        MediaShape::Unknown(_) => (-1, "8".into()),
    };
    let (tail_mode, tail_len, tail_axis) = match &m.tail {
        None => (0, "0".into(), 0),
        Some(t) => (
            if t.at_start { 1 } else { 2 },
            t.len_dots.to_string(),
            axis_to_i32(&t.axis),
        ),
    };
    let (fold_at, fold_parts, fold_axis) = match &m.fold {
        None => (String::new(), "2".into(), 0),
        Some(f) => (
            f.at_dots.to_string(),
            f.parts.to_string(),
            axis_to_i32(&f.axis),
        ),
    };
    let repeat_mode = match &label.repeat {
        Repeat::None => 0,
        Repeat::Copy => 1,
        Repeat::Flip => 2,
        Repeat::Unknown(_) => -1,
    };
    let hidden_summary = match hidden_count {
        0 => "No hidden elements".into(),
        1 => "1 hidden element".into(),
        n => format!("{n} hidden elements"),
    };
    let csv_path = match &label.data {
        Some(DataBinding::Known(KnownBinding::CsvFile(f))) => f.path.clone(),
        _ => String::new(),
    };
    MediaForm {
        summary,
        shape_kind,
        shape_radius,
        tail_mode,
        tail_len,
        tail_axis,
        fold_at,
        fold_parts,
        fold_axis,
        repeat_mode,
        inset_feed_start: c.inset.feed_start.to_string(),
        inset_feed_end: c.inset.feed_end.to_string(),
        inset_head_start: c.inset.head_start.to_string(),
        inset_head_end: c.inset.head_end.to_string(),
        csv_path,
        hidden_summary,
        hidden_count: i32::try_from(hidden_count).unwrap_or(i32::MAX),
    }
}

/// Validate and convert an edited [`MediaForm`] back into
/// `(Media, Repeat, Insets, Option<DataBinding>)`.
pub fn parse_apply(
    current: &Label,
    form: &MediaForm,
) -> Result<(Media, Repeat, Insets, Option<DataBinding>), String> {
    let shape = match form.shape_kind {
        0 => MediaShape::Known(KnownShape::Rect),
        1 => {
            let radius = parse_int("Corner radius", &form.shape_radius)?;
            if radius <= 0 {
                return Err("Corner radius must be at least 1 dot".into());
            }
            MediaShape::Known(KnownShape::RoundedRect { radius })
        }
        2 => MediaShape::Known(KnownShape::Circle),
        -1 if matches!(current.media.shape, MediaShape::Unknown(_)) => current.media.shape.clone(),
        _ => return Err("Choose a die-cut shape: rectangle, rounded or circle".into()),
    };

    let tail = match form.tail_mode {
        0 => None,
        1 | 2 => {
            let len_dots = parse_int("Tail length", &form.tail_len)?;
            let axis = axis_from_i32(form.tail_axis, current.media.tail.as_ref().map(|t| &t.axis))?;
            let span = axis_span(current, &axis);
            if len_dots <= 0 {
                return Err("Tail length must be at least 1 dot".into());
            }
            if let Some(limit) = span
                && len_dots >= limit
            {
                return Err(format!(
                    "Tail length must be less than the {limit}-dot canvas along that axis"
                ));
            }
            Some(Tail {
                at_start: form.tail_mode == 1,
                len_dots,
                axis,
            })
        }
        _ => return Err("Choose a tail placement: none, start or end".into()),
    };

    let fold_trimmed = form.fold_at.trim();
    let fold = if fold_trimmed.is_empty() {
        None
    } else {
        let at_dots = parse_int("Fold crease", fold_trimmed)?;
        let parts_i = parse_int("Fold parts", &form.fold_parts)?;
        if !(2..=255).contains(&parts_i) {
            return Err("Fold parts must be a whole number from 2 to 255".into());
        }
        let axis = axis_from_i32(form.fold_axis, current.media.fold.as_ref().map(|f| &f.axis))?;
        let span = axis_span(current, &axis);
        if at_dots <= 0 {
            return Err("Fold crease must be at least 1 dot".into());
        }
        if let Some(limit) = span
            && at_dots >= limit
        {
            return Err(format!(
                "Fold crease must be less than the {limit}-dot canvas along that axis"
            ));
        }
        Some(Fold {
            at_dots,
            parts: parts_i as u8,
            axis,
        })
    };

    let repeat = match form.repeat_mode {
        0 => Repeat::None,
        1 => Repeat::Copy,
        2 => Repeat::Flip,
        -1 if matches!(current.repeat, Repeat::Unknown(_)) => current.repeat.clone(),
        _ => return Err("Choose a repeat mode: none, copy or flip".into()),
    };

    let inset = Insets {
        feed_start: parse_nonneg("Feed start inset", &form.inset_feed_start)?,
        feed_end: parse_nonneg("Feed end inset", &form.inset_feed_end)?,
        head_start: parse_nonneg("Head start inset", &form.inset_head_start)?,
        head_end: parse_nonneg("Head end inset", &form.inset_head_end)?,
    };

    let csv_trimmed = form.csv_path.trim();
    let data = if csv_trimmed.is_empty() {
        match &current.data {
            Some(DataBinding::Unknown(_)) => current.data.clone(),
            _ => None,
        }
    } else {
        match &current.data {
            Some(DataBinding::Known(KnownBinding::CsvFile(existing))) => {
                let mut updated = existing.clone();
                updated.path = csv_trimmed.to_string();
                Some(DataBinding::Known(KnownBinding::CsvFile(updated)))
            }
            _ => {
                let delimiter = if std::path::Path::new(csv_trimmed)
                    .extension()
                    .is_some_and(|e| e.eq_ignore_ascii_case("tsv"))
                {
                    '\t'
                } else {
                    ','
                };
                Some(DataBinding::Known(KnownBinding::CsvFile(CsvFile {
                    path: csv_trimmed.to_string(),
                    delimiter,
                    has_header: true,
                    unknown: Default::default(),
                })))
            }
        }
    };

    let media = Media {
        feed_tenths_mm: current.media.feed_tenths_mm,
        head_tenths_mm: current.media.head_tenths_mm,
        shape,
        tail,
        fold,
    };
    Ok((media, repeat, inset, data))
}

fn axis_to_i32(axis: &Axis) -> i32 {
    match axis {
        Axis::Feed => 0,
        Axis::Head => 1,
        Axis::Unknown(_) => -1,
    }
}

fn axis_from_i32(v: i32, existing: Option<&Axis>) -> Result<Axis, String> {
    match v {
        0 => Ok(Axis::Feed),
        1 => Ok(Axis::Head),
        -1 if matches!(existing, Some(Axis::Unknown(_))) => Ok(existing.unwrap().clone()),
        _ => Err("Choose an axis: feed or head".into()),
    }
}

fn axis_span(label: &Label, axis: &Axis) -> Option<i32> {
    match axis {
        Axis::Feed => Some(label.canvas.feed),
        Axis::Head => Some(label.canvas.head),
        Axis::Unknown(_) => None,
    }
}

fn parse_int(name: &str, text: &str) -> Result<i32, String> {
    text.trim()
        .parse::<i32>()
        .map_err(|_| format!("{name} must be a whole number of dots"))
}

fn parse_nonneg(name: &str, text: &str) -> Result<i32, String> {
    let v = parse_int(name, text)?;
    if v < 0 {
        return Err(format!("{name} cannot be negative"));
    }
    Ok(v)
}

#[cfg(test)]
mod tests {
    use super::*;
    use relabel_render::target::Dpmm;

    fn sample() -> Label {
        let mut l = Label::new(320, 96, Dpmm::DPI_203);
        l.media.feed_tenths_mm = 400;
        l.media.head_tenths_mm = 120;
        l
    }

    #[test]
    fn round_trips_media_repeat_and_insets() {
        let mut l = sample();
        l.media.shape = MediaShape::Known(KnownShape::RoundedRect { radius: 12 });
        l.media.tail = Some(Tail {
            at_start: true,
            len_dots: 40,
            axis: Axis::Feed,
        });
        l.media.fold = Some(Fold {
            at_dots: 160,
            parts: 2,
            axis: Axis::Feed,
        });
        l.repeat = Repeat::Flip;
        l.canvas.inset = Insets {
            feed_start: 8,
            feed_end: 4,
            head_start: 2,
            head_end: 2,
        };
        let form = from_label(&l, 2);
        assert_eq!(form.hidden_summary, "2 hidden elements");
        let (media, repeat, inset, data) = parse_apply(&l, &form).expect("valid");
        assert_eq!(media, l.media);
        assert_eq!(repeat, Repeat::Flip);
        assert_eq!(inset, l.canvas.inset);
        assert_eq!(data, None);
    }

    #[test]
    fn preserves_unknown_shape_and_repeat_when_untouched() {
        let mut l = sample();
        l.media.shape = MediaShape::Unknown(serde_json::json!({"kind": "oval"}));
        l.repeat = Repeat::Unknown(serde_json::json!("tile"));
        let form = from_label(&l, 0);
        assert_eq!(form.shape_kind, -1);
        assert_eq!(form.repeat_mode, -1);
        let (media, repeat, _, _) = parse_apply(&l, &form).expect("preserved");
        assert_eq!(media.shape, l.media.shape);
        assert_eq!(repeat, l.repeat);
    }

    #[test]
    fn rejects_invalid_radius_tail_fold_and_insets() {
        let l = sample();
        let mut form = from_label(&l, 0);
        form.shape_kind = 1;
        form.shape_radius = "0".into();
        assert!(parse_apply(&l, &form).is_err());

        let mut form = from_label(&l, 0);
        form.tail_mode = 1;
        form.tail_len = "320".into();
        assert!(parse_apply(&l, &form).is_err());

        let mut form = from_label(&l, 0);
        form.fold_at = "160".into();
        form.fold_parts = "1".into();
        assert!(parse_apply(&l, &form).is_err());

        let mut form = from_label(&l, 0);
        form.inset_feed_start = "-1".into();
        assert!(parse_apply(&l, &form).is_err());
    }
}
