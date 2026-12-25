#![no_main]

use libfuzzer_sys::fuzz_target;
use relabel_proto::parse::{self, ConnectResult, Heartbeat, PrintStatus, RfidTag, StatusData};

fuzz_target!(|data: &[u8]| {
    let _ = ConnectResult::parse(data);
    let _ = StatusData::parse(data);
    let _ = PrintStatus::parse(data);
    let _ = RfidTag::parse(data);
    let _ = Heartbeat::parse_advanced1(data, None);
    let _ = Heartbeat::parse_advanced1(data, Some(512));
    let _ = Heartbeat::parse_advanced2(data, None);
    let _ = Heartbeat::parse_advanced2(data, Some(2320));
    let _ = parse::model_id(data);
    let _ = parse::serial_number(data);
    let _ = parse::battery_percent(data);
    let _ = parse::version(data);
    let _ = parse::page_index(data);
    let _ = parse::accepted(data);
});
