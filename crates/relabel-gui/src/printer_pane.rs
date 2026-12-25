//! Formatting and pure logic for the Printer, Devices & Protocol Log pane.
//!
//! Zero toolkit types so every formatter, RFID description, heartbeat summary,
//! and protocol log renderer is tested directly with ordinary unit tests.

use crate::fresh;
use crate::prefs::{OverridePrefs, Prefs, SavedPrinter};
use relabel_core::TraceEntry;
use relabel_core::link::{Facts, NotPrintable, Overrides, RfidResult, Seen};
use relabel_core::transport::serial::SerialPortInfo;
use relabel_proto::parse::RfidTag;
use relabel_proto::{LabelType, PrintFlow};

pub const RFID_READ_ONLY_NOTE: &str = "Read-only: relabel never writes RFID tags. \
     An unrecognised tag usually prints lightly rather than refusing.";

pub const CALIBRATION_WARNING: &str = "Warning: on a B1, positioning calibration ejects \
     roughly 15 cm of paper without retracting it.";

pub const SERIAL_HELP_NOTE: &str = "USB serial adapters and paired Classic Bluetooth printers \
     appear here (COM* on Windows, /dev/cu.* on macOS, /dev/ttyUSB* or /dev/rfcomm* on Linux).";

/// Format one serial port for the Devices tab.
pub fn format_serial_port(p: &SerialPortInfo) -> (String, String) {
    let face = crate::choose::clean_display(&p.label, 80);
    let says = format!(
        "Connect to serial port {}",
        crate::choose::clean_display(&p.path, 64)
    );
    (face, says)
}

/// Map `Option<PrintFlow>` to the UI selector index (`0` = Auto, `1..=5` = flows).
pub fn flow_index(flow: Option<PrintFlow>) -> i32 {
    match flow {
        None => 0,
        Some(PrintFlow::Base) => 1,
        Some(PrintFlow::Mid) => 2,
        Some(PrintFlow::High) => 3,
        Some(PrintFlow::V4) => 4,
        Some(PrintFlow::V5) => 5,
    }
}

pub fn flow_from_index(idx: i32) -> Option<PrintFlow> {
    match idx {
        1 => Some(PrintFlow::Base),
        2 => Some(PrintFlow::Mid),
        3 => Some(PrintFlow::High),
        4 => Some(PrintFlow::V4),
        5 => Some(PrintFlow::V5),
        _ => None,
    }
}

pub fn flow_name(flow: PrintFlow) -> &'static str {
    match flow {
        PrintFlow::Base => "Base",
        PrintFlow::Mid => "Mid",
        PrintFlow::High => "High",
        PrintFlow::V4 => "V4",
        PrintFlow::V5 => "V5",
    }
}

pub fn parse_flow_name(s: &str) -> Option<PrintFlow> {
    match s.trim().to_ascii_lowercase().as_str() {
        "base" => Some(PrintFlow::Base),
        "mid" => Some(PrintFlow::Mid),
        "high" => Some(PrintFlow::High),
        "v4" => Some(PrintFlow::V4),
        "v5" => Some(PrintFlow::V5),
        _ => None,
    }
}

pub fn overrides_from_prefs(p: &OverridePrefs) -> Overrides {
    Overrides {
        flow: p.flow.as_deref().and_then(parse_flow_name),
        printhead_px: p.printhead_px.filter(|&px| (8..=2048).contains(&px)),
        pace_ms: p.pace_ms.filter(|&ms| ms <= 10_000),
        zero_counters: p.zero_counters,
        model_choice: p.model_choice.clone(),
    }
}

pub fn prefs_from_overrides(o: &Overrides) -> OverridePrefs {
    OverridePrefs {
        flow: o.flow.map(|f| flow_name(f).to_owned()),
        printhead_px: o.printhead_px,
        pace_ms: o.pace_ms,
        zero_counters: o.zero_counters,
        model_choice: o.model_choice.clone(),
    }
}

/// Validate raw form inputs from the M5 Overrides controls.
pub fn parse_overrides(
    flow_idx: i32,
    head_text: &str,
    pace_text: &str,
    zero_counters: bool,
    model_choice: Option<String>,
) -> Result<Overrides, String> {
    let head_trimmed = head_text.trim();
    let printhead_px = if head_trimmed.is_empty() {
        None
    } else {
        let px = head_trimmed.parse::<u16>().map_err(|_| {
            "Head width override must be a whole number from 8 to 2048 dots".to_owned()
        })?;
        if !(8..=2048).contains(&px) {
            return Err("Head width override must be between 8 and 2048 dots".into());
        }
        Some(px)
    };
    let pace_trimmed = pace_text.trim();
    let pace_ms = if pace_trimmed.is_empty() {
        None
    } else {
        let ms = pace_trimmed
            .parse::<u64>()
            .map_err(|_| "Pace override must be a whole number from 0 to 10000 ms".to_owned())?;
        if ms > 10_000 {
            return Err("Pace override must be between 0 and 10000 ms".into());
        }
        Some(ms)
    };
    Ok(Overrides {
        flow: flow_from_index(flow_idx),
        printhead_px,
        pace_ms,
        zero_counters,
        model_choice,
    })
}

/// Visible banner text whenever any M5 override is non-default (empty when default).
pub fn format_overrides_banner(o: &Overrides) -> String {
    if o.is_default() {
        return String::new();
    }
    let mut parts = Vec::new();
    if let Some(ref m) = o.model_choice {
        parts.push(format!("model {m}"));
    }
    if let Some(f) = o.flow {
        parts.push(format!("flow {}", flow_name(f)));
    }
    if let Some(px) = o.printhead_px {
        parts.push(format!("head {px} dots"));
    }
    if let Some(ms) = o.pace_ms {
        parts.push(format!("pace {ms} ms"));
    }
    if o.zero_counters {
        parts.push("zero counters".into());
    }
    format!("Non-default overrides active: {}", parts.join(", "))
}

/// Format one BLE scan result as `(face, accessible_description)`.
pub fn format_ble_device(s: &Seen) -> (String, String) {
    let face = match (s.heard, s.rssi) {
        (true, Some(rssi)) => format!("{} ({rssi} dBm)", s.name),
        (true, None) => s.name.clone(),
        (false, _) => format!("{} (not heard just now)", s.name),
    };
    let says = format!("Connect to {} over Bluetooth", s.name);
    (face, says)
}

/// Format a saved printer entry as `(face, accessible_description)`.
pub fn format_saved_printer(p: &SavedPrinter) -> (String, String) {
    let model = p
        .model
        .as_deref()
        .map(|m| format!(" ({m})"))
        .unwrap_or_default();
    let kind = if p.transport == "serial" {
        "Serial"
    } else {
        "BLE"
    };
    let face = format!("{} [{kind}]{model}", p.name);
    let says = format!("Saved {kind} printer {}", p.name);
    (face, says)
}

/// Format the connected printer's full identity and live display-only state.
pub fn format_identity_and_state(facts: Option<&Facts>) -> (String, String) {
    let Some(f) = facts else {
        return (
            "No printer connected. Scan for Bluetooth devices in the Devices tab to connect."
                .into(),
            "Connect to a printer to inspect battery, cover, paper and heartbeat state.".into(),
        );
    };

    let mut id_lines = Vec::new();
    id_lines.push(format!("Device: {}", f.name));
    match (&f.printable, f.model) {
        (Ok(()), Some(m)) => {
            id_lines.push(format!(
                "Model: {} ({}-dot head at {} dpi, {:?} feed)",
                m.name, f.head, f.dpi, f.direction
            ));
        }
        (Err(NotPrintable::CandidatesDisagree { names }), _) => {
            id_lines.push(format!(
                "Model: ambiguous ({}) — choose the exact model or override head width",
                names.join(" or ")
            ));
        }
        _ => {
            id_lines.push("Model: unknown to this build's registry".into());
        }
    }
    if let Some(wid) = f.model_id {
        id_lines.push(format!("Wire ID: {wid} (0x{wid:04X})"));
    }
    if let Some(serial) = &f.details.serial {
        id_lines.push(format!("Serial: {serial}"));
    }
    if let Some(fw) = &f.firmware {
        id_lines.push(format!("Firmware: {fw}"));
    }
    if let Some(hw) = &f.details.hardware {
        id_lines.push(format!("Hardware: {hw}"));
    }
    id_lines.push(format!(
        "Protocol: level {}{}, print flow {:?}, max write {} bytes",
        f.protocol,
        if f.protocol_assumed { " (assumed)" } else { "" },
        f.flow,
        f.max_write
    ));
    if !f.details.missing.is_empty() {
        id_lines.push(format!(
            "Unanswered reads: {}",
            f.details.missing.join(", ")
        ));
    }

    let mut st_lines = Vec::new();
    if let Some(b) = f.battery_percent {
        st_lines.push(format!("Battery: about {b}% (approximate, 0-4 scale)"));
    } else {
        st_lines.push("Battery: not reported".into());
    }
    if let Some(level) = f.details.auto_shutdown {
        let mins = auto_shutdown_says(level);
        st_lines.push(format!("Auto-shutdown: {mins}"));
    }
    if let Some(hb) = &f.details.heartbeat {
        let mut parts = Vec::new();
        if let Some(c) = hb.charge {
            parts.push(format!("charge raw {c}"));
        }
        if let Some(t) = hb.temperature {
            parts.push(format!("head temp raw {t}"));
        }
        if let Some(closed) = hb.lid_closed {
            parts.push(format!("lid {}", if closed { "closed" } else { "open" }));
        }
        if let Some(paper) = hb.paper_inserted {
            parts.push(format!(
                "paper {}",
                if paper { "inserted" } else { "absent" }
            ));
        }
        if let Some(ok) = hb.paper_rfid_ok {
            parts.push(format!("paper RFID {}", if ok { "ok" } else { "unready" }));
        }
        if let Some(ok) = hb.ribbon_rfid_ok {
            parts.push(format!("ribbon RFID {}", if ok { "ok" } else { "unready" }));
        }
        if let Some(ins) = hb.ribbon_inserted {
            parts.push(format!(
                "ribbon {}",
                if ins { "inserted" } else { "absent" }
            ));
        }
        if !parts.is_empty() {
            st_lines.push(format!("Heartbeat (display-only): {}", parts.join(", ")));
        }
    } else {
        st_lines.push("Heartbeat (display-only): no live fields reported".into());
    }

    (id_lines.join("\n"), st_lines.join("\n"))
}

pub fn auto_shutdown_says(level: u8) -> String {
    match level {
        1 => "15 minutes (level 1)".into(),
        2 => "30 minutes (level 2)".into(),
        3 => "45 minutes (level 3)".into(),
        4 => "60 minutes (level 4)".into(),
        other => format!("level {other}"),
    }
}

/// Format an RFID read result, enriching it with any locally learned roll size.
pub fn format_rfid(result: Option<&RfidResult>, prefs: &Prefs) -> (String, Option<String>) {
    match result {
        None => (
            "Press Read RFID tag to inspect the loaded roll (read-only).".into(),
            None,
        ),
        Some(RfidResult::NoTag) => (
            "No RFID tag reported by the printer (the roll may have no chip).".into(),
            None,
        ),
        Some(RfidResult::BrokenFirmware { firmware }) => (
            format!(
                "The printer did not answer the tag read. Firmware {firmware} is listed in the \
                 model registry as having broken RFID reads, so this is the firmware rather than \
                 the roll."
            ),
            None,
        ),
        Some(RfidResult::NoAnswer) => (
            "The printer did not answer the tag read (normal on models without RFID or with \
             third-party rolls)."
                .into(),
            None,
        ),
        Some(RfidResult::Failed(why)) => (format!("RFID read failed: {why}"), None),
        Some(RfidResult::Tag(tag)) => {
            let text = format_tag(tag, prefs);
            let barcode = (!tag.barcode.trim().is_empty()).then(|| tag.barcode.clone());
            (text, barcode)
        }
    }
}

fn format_tag(tag: &RfidTag, prefs: &Prefs) -> String {
    let label_type = LabelType::from_code(u64::from(tag.consumable_type));
    let mut lines = vec![
        format!("UUID: {}", tag.uuid_hex()),
        format!(
            "Barcode / SKU: {}",
            if tag.barcode.is_empty() {
                "(none)"
            } else {
                &tag.barcode
            }
        ),
        format!(
            "Serial: {}",
            if tag.serial.is_empty() {
                "(none)"
            } else {
                &tag.serial
            }
        ),
        format!(
            "Count: {} used of {} ({} remaining)",
            tag.used,
            tag.total,
            tag.remaining()
        ),
        format!(
            "Consumable type: {} (code {})",
            label_type.label(),
            tag.consumable_type
        ),
    ];
    if let Some(cap) = tag.capacity {
        lines.push(format!("Capacity: {cap}"));
    }
    if let Some(learned) = prefs.roll_for(&tag.barcode) {
        lines.push(format!(
            "Remembered roll size: {} \u{d7} {} mm{}",
            fresh::mm(learned.feed_tenths_mm),
            fresh::mm(learned.head_tenths_mm),
            if learned.note.is_empty() {
                String::new()
            } else {
                format!(" ({})", learned.note)
            }
        ));
    }
    lines.join("\n")
}

/// Format protocol trace entries as a plain-text log suitable for display and
/// pasting into bug reports.
pub fn format_trace(entries: &[TraceEntry]) -> String {
    if entries.is_empty() {
        return "No protocol frames recorded yet. Connect to a printer, then press Refresh log."
            .into();
    }
    let mut out = String::with_capacity(entries.len() * 64);
    for (i, e) in entries.iter().enumerate() {
        if i > 0 {
            out.push('\n');
        }
        let dir = if e.outbound { "TX" } else { "RX" };
        let hex = e
            .bytes
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<Vec<_>>()
            .join(" ");
        out.push_str(&format!(
            "+{:>6}ms {dir} 0x{:02X} {:<20} {hex}",
            e.at_ms, e.id, e.name
        ));
    }
    out
}

pub fn format_trace_summary(entries: &[TraceEntry], connected: bool) -> String {
    if entries.is_empty() {
        "No frames recorded yet.".into()
    } else if connected {
        format!("{} frames (live session)", entries.len())
    } else {
        format!("{} frames (last closed session)", entries.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::prefs::LearnedRoll;
    use relabel_core::link::mock;

    #[test]
    fn formats_connected_identity_and_missing_state_clearly() {
        let (id, st) = format_identity_and_state(None);
        assert!(id.contains("No printer connected"));
        assert!(st.contains("Connect"));

        let f = mock::facts(2320, mock::D110_M_NAME);
        let (id, st) = format_identity_and_state(Some(&f));
        assert!(id.contains("D110_M"), "{id}");
        assert!(id.contains("2320"), "{id}");
        assert!(id.contains("GB28010920"), "{id}");
        assert!(id.contains("4.17"), "{id}");
        assert!(st.contains("approximate"), "{st}");
    }

    #[test]
    fn formats_rfid_states_and_learned_roll_size() {
        let mut prefs = Prefs::default();
        let (no_tag, bc) = format_rfid(Some(&RfidResult::NoTag), &prefs);
        assert!(no_tag.contains("No RFID tag"));
        assert_eq!(bc, None);

        let (no_ans, _) = format_rfid(Some(&RfidResult::NoAnswer), &prefs);
        assert!(no_ans.contains("did not answer"));

        let (broken, _) = format_rfid(
            Some(&RfidResult::BrokenFirmware {
                firmware: "3.01".into(),
            }),
            &prefs,
        );
        assert!(broken.contains("3.01"));
        assert!(broken.contains("firmware"));

        prefs.remember_roll(
            "T1240",
            LearnedRoll {
                feed_tenths_mm: 400,
                head_tenths_mm: 120,
                label_type: Some(1),
                note: "D110_M".into(),
            },
        );
        let tag = RfidTag {
            uuid: [0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08],
            barcode: "T1240".into(),
            serial: "S1".into(),
            total: 160,
            used: 10,
            consumable_type: 1,
            capacity: Some(160),
        };
        let (text, bc) = format_rfid(Some(&RfidResult::Tag(Box::new(tag))), &prefs);
        assert_eq!(bc.as_deref(), Some("T1240"));
        assert!(text.contains("150 remaining"), "{text}");
        assert!(text.contains("40 \u{d7} 12 mm"), "{text}");
    }

    #[test]
    fn formats_trace_lines_with_direction_opcode_and_hex() {
        let entries = vec![
            TraceEntry {
                outbound: true,
                at_ms: 12,
                id: 0xC1,
                name: "Connect",
                bytes: vec![0x03, 0x55, 0x55, 0xC1, 0x01, 0x01, 0xC1, 0xAA, 0xAA],
            },
            TraceEntry {
                outbound: false,
                at_ms: 28,
                id: 0xC2,
                name: "Connect",
                bytes: vec![0x55, 0x55, 0xC2, 0x01, 0x03, 0xC0, 0xAA, 0xAA],
            },
        ];
        let text = format_trace(&entries);
        assert!(text.contains("+    12ms TX 0xC1 Connect"), "{text}");
        assert!(text.contains("+    28ms RX 0xC2 Connect"), "{text}");
        assert!(text.contains("03 55 55 c1"), "{text}");
    }

    #[test]
    fn overrides_parse_validate_round_trip_and_format_banner() {
        let parsed = parse_overrides(4, "192", "0", true, Some("D110".into())).unwrap();
        assert_eq!(parsed.flow, Some(PrintFlow::V4));
        assert_eq!(parsed.printhead_px, Some(192));
        assert_eq!(parsed.pace_ms, Some(0));
        assert!(parsed.zero_counters);
        assert_eq!(parsed.model_choice.as_deref(), Some("D110"));

        let prefs = prefs_from_overrides(&parsed);
        assert_eq!(overrides_from_prefs(&prefs), parsed);

        let banner = format_overrides_banner(&parsed);
        assert!(banner.contains("Non-default overrides active"), "{banner}");
        assert!(banner.contains("D110") && banner.contains("V4") && banner.contains("192"));
        assert!(format_overrides_banner(&Overrides::default()).is_empty());

        assert!(parse_overrides(0, "4", "", false, None).is_err());
        assert!(parse_overrides(0, "", "20000", false, None).is_err());
    }
}
