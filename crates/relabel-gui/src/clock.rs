//! Local wall-clock time for `{dt}` bindings in the desktop editor.

use chrono::{Datelike, Local, Timelike};
use relabel_render::datetime::CivilTime;

/// Current local wall-clock time and UTC offset.
pub fn local_now() -> CivilTime {
    let dt = Local::now();
    let year = u16::try_from(dt.year().clamp(1, 9999)).unwrap_or(1970);
    let offset_minutes = (dt.offset().local_minus_utc() / 60) as i16;
    CivilTime::new(
        year,
        dt.month() as u8,
        dt.day() as u8,
        dt.hour() as u8,
        dt.minute() as u8,
        dt.second().min(59) as u8,
        (dt.nanosecond() / 1_000_000).min(999) as u16,
        offset_minutes,
    )
    .expect("chrono::Local::now produces a valid civil time")
}

#[cfg(test)]
mod tests {
    use super::*;
    use relabel_render::datetime::format_dt;

    #[test]
    fn local_now_formats_as_a_real_date_and_time() {
        let t = local_now();
        let s = format_dt(&t, Some("YYYY-MM-DD HH:mm:ss"));
        assert_eq!(s.len(), 19, "{s}");
        assert_eq!(&s[4..5], "-");
        assert_eq!(&s[7..8], "-");
    }
}
