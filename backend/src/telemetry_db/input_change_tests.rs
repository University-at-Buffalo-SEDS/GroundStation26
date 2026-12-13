//! A physical input or reference change is refused only while a recording that
//! an operator started, or an event capture, is running: never because of the
//! always-on rolling store alone, which has no stop.
use super::*;
use crate::recording_store::{CaptureBrief, EventKind};

fn capture() -> CaptureBrief {
    CaptureBrief {
        kind: EventKind::Launch,
        title: "Launch".into(),
        label: "launch".into(),
        event_start_ms: 1,
        event_end_ms: None,
    }
}

#[test]
fn the_always_on_rolling_store_alone_allows_the_change() {
    let mut status = RecordingStatusMsg::new(RecordingModeWire::Recording, None);
    status.always_on = true;
    assert!(!status.blocks_physical_input_change());
}

#[test]
fn an_event_capture_on_the_rolling_store_refuses_the_change() {
    let mut status = RecordingStatusMsg::new(RecordingModeWire::Recording, None);
    status.always_on = true;
    status.captures.push(capture());
    assert!(status.blocks_physical_input_change());
}

#[test]
fn an_operator_recording_refuses_the_change() {
    for mode in [RecordingModeWire::Recording, RecordingModeWire::Paused] {
        assert!(RecordingStatusMsg::new(mode, None).blocks_physical_input_change());
    }
    assert!(!RecordingStatusMsg::new(RecordingModeWire::Idle, None).blocks_physical_input_change());
}
