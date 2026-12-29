//! Every ABORT the station can build fits one radio frame, so it is never
//! chunked: a chunked frame is not exempt from the side owner limit
//! (`radio_io::transport::is_safing_frame`). The station router and an FC
//! router join over the radio side with the station's own side options
//! (192 B frames). Each ABORT the station queues must go out as a canonical
//! ABORT frame no longer than that, and reach the FC.
use super::commands::{self, MAX_ABORT_PAYLOAD_BYTES};
use sedsnet::packet::Packet;
use sedsnet::router::{EndpointHandler, Router, RouterConfig};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

type Wire = Arc<Mutex<VecDeque<Vec<u8>>>>;

/// The canonical ABORT frames the station put on the radio after `queue`,
/// and the ABORT payloads the FC received.
fn radio_abort(queue: impl FnOnce(&Arc<Router>)) -> (Vec<Vec<u8>>, Vec<Vec<u8>>) {
    let (frames, received) = radio_capture("GS", |_, _| {}, queue);
    let abort = crate::telemetry_schema::data_type("ABORT");
    let frames = frames
        .into_iter()
        .filter(|frame| {
            sedsnet::wire_format::peek_frame_info(frame).is_ok_and(|info| info.envelope.ty == abort)
        })
        .collect();
    (frames, received)
}

/// Every frame a station router with sender `sender` put on the radio side
/// toward the FC after `queue` (after `setup` saw both routers, before
/// discovery), and the ABORT payloads the FC received.
pub(super) fn radio_capture(
    sender: &str,
    setup: impl FnOnce(&Arc<Router>, &Router),
    queue: impl FnOnce(&Arc<Router>),
) -> (Vec<Vec<u8>>, Vec<Vec<u8>>) {
    let _tuning = crate::RUNTIME_TUNING_TEST_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let previous = sedsnet::config::runtime_tuning_config();
    sedsnet::config::set_runtime_tuning_config(crate::network_delivery_tuning()).unwrap();
    crate::telemetry_schema::initialize().unwrap();
    let abort = crate::telemetry_schema::data_type("ABORT");
    let now = Arc::new(AtomicU64::new(1_000));
    let (gs_clock, fc_clock) = (now.clone(), now.clone());
    let gs = Arc::new(Router::new_with_clock(
        RouterConfig::new([]).with_sender(sender),
        Box::new(move || gs_clock.load(Ordering::Relaxed)),
    ));
    let received: Arc<Mutex<Vec<Vec<u8>>>> = Default::default();
    let seen = received.clone();
    let fc = Router::new_with_clock(
        RouterConfig::new([EndpointHandler::new_packet_handler(
            crate::telemetry_schema::endpoint("FLIGHT_CONTROLLER"),
            move |packet: &Packet| {
                if packet.data_type() == abort {
                    seen.lock().unwrap().push(packet.payload().to_vec());
                }
                Ok(())
            },
        )])
        .with_sender("FC"),
        Box::new(move || fc_clock.load(Ordering::Relaxed)),
    );
    // The station's default AV-bay radio link (RFD900x over serial).
    let link = crate::comms_config::CommsLinksConfig::default().av_bay;
    let opts = crate::rocket_router_side_options(&link, false);
    let (to_fc, to_gs): (Wire, Wire) = Default::default();
    let queue_fc = to_fc.clone();
    let gs_side = gs.add_side_packed_with_options(
        "rocket_comms",
        move |frame: &[u8]| {
            queue_fc.lock().unwrap().push_back(frame.to_vec());
            Ok(())
        },
        opts.clone(),
    );
    let queue_gs = to_gs.clone();
    let fc_side = fc.add_side_packed_with_options(
        "radio",
        move |frame: &[u8]| {
            queue_gs.lock().unwrap().push_back(frame.to_vec());
            Ok(())
        },
        opts,
    );
    setup(&gs, &fc);
    let mut sent = Vec::new();
    let mut pump = |watch: bool| {
        for _ in 0..8 {
            let frames: Vec<_> = to_fc.lock().unwrap().drain(..).collect();
            for frame in frames {
                if watch {
                    sent.push(frame.clone());
                }
                let _ = fc.rx_packed_from_side(&frame, fc_side);
                let _ = fc.process_all_queues();
            }
            let frames: Vec<_> = to_gs.lock().unwrap().drain(..).collect();
            for frame in frames {
                let _ = gs.rx_packed_from_side(&frame, gs_side);
                let _ = gs.process_all_queues();
            }
            let _ = gs.process_all_queues();
            let _ = gs.periodic(0);
            let _ = fc.periodic(0);
        }
    };
    for _ in 0..40 {
        let _ = gs.announce_discovery();
        let _ = fc.announce_discovery();
        pump(false);
        now.fetch_add(50, Ordering::Relaxed);
    }
    queue(&gs);
    for _ in 0..20 {
        pump(true);
        now.fetch_add(50, Ordering::Relaxed);
    }
    sedsnet::config::set_runtime_tuning_config(previous).unwrap();
    let received = received.lock().unwrap().clone();
    (sent, received)
}

/// A chunked ABORT would show up as SDT chunks, not as a canonical ABORT
/// frame, so one canonical frame on the air plus delivery proves no chunking.
fn assert_one_frame(case: &str, frames: &[Vec<u8>], received: &[Vec<u8>], payload: &[u8]) {
    assert!(
        received.iter().any(|p| p == payload),
        "{case}: the FC did not receive the {} B ABORT",
        payload.len()
    );
    assert!(!frames.is_empty(), "{case}: no single-frame ABORT went out");
    for frame in frames {
        assert!(
            frame.len() <= crate::RADIO_SIDE_MAX_FRAME_BYTES,
            "{case}: a {} B ABORT frame went out",
            frame.len()
        );
    }
}

#[test]
fn abort_payload_is_cut_on_a_char_boundary() {
    let short = "SEDS_AUTO_ABORT_V1:short";
    assert_eq!(commands::capped_abort_payload(short), short);
    // Two-byte characters straddle the cap.
    let long = format!(
        "{}{}",
        "x".repeat(MAX_ABORT_PAYLOAD_BYTES - 1),
        "Å".repeat(8)
    );
    let capped = commands::capped_abort_payload(&long);
    assert_eq!(capped.len(), MAX_ABORT_PAYLOAD_BYTES - 1);
    assert!(long.starts_with(capped));
}

#[test]
fn every_abort_the_station_builds_fits_one_radio_frame() {
    // The longest automatic reason, ending in multi-byte text so the cut
    // lands inside a character.
    let reason = format!("{}{}", "x".repeat(MAX_ABORT_PAYLOAD_BYTES), "Å".repeat(64));
    let full = format!("SEDS_AUTO_ABORT_V1:{reason}");
    let capped = commands::capped_abort_payload(&full).to_string();
    assert!(capped.starts_with("SEDS_AUTO_ABORT_V1:"));
    let (frames, received) = radio_abort(move |gs| {
        commands::queue_automatic_abort_packet(
            gs,
            &reason,
            crate::abort_retirement::AbortCause::Unknown(reason.clone()),
        )
        .unwrap();
    });
    assert_one_frame(
        "automatic, longest reason",
        &frames,
        &received,
        capped.as_bytes(),
    );

    // The operator's ABORT, untimed and with a known original.
    for (case, wire, payload) in [
        (
            "operator, untimed",
            crate::manual_abort_intent::WirePolicy::UNTIMED,
            commands::MANUAL_ABORT_PREFIX.to_string(),
        ),
        (
            "operator, untimed with its header stamp (A20)",
            crate::manual_abort_intent::WirePolicy::Untimed(crate::network_stamp::Stamp::new(
                u16::MAX,
                crate::network_stamp::MAX_KEYED_MS - 1,
            )),
            commands::MANUAL_ABORT_PREFIX.to_string(),
        ),
        (
            "operator, known UTC",
            crate::manual_abort_intent::WirePolicy::KnownUtc(crate::network_stamp::Stamp::new(
                u16::MAX,
                i64::MAX,
            )),
            format!("{}K", commands::MANUAL_ABORT_PREFIX),
        ),
    ] {
        let (frames, received) = radio_abort(move |gs| {
            commands::queue_manual_abort_wire_receipted(gs, wire).unwrap();
        });
        assert_one_frame(case, &frames, &received, payload.as_bytes());
    }

    // The main loop's command path, and the longest text it could carry.
    for text in [
        "Manual Abort Command Issued".to_string(),
        "Å".repeat(4 * MAX_ABORT_PAYLOAD_BYTES),
    ] {
        let expected = commands::capped_abort_payload(&text).to_string();
        let (frames, received) = radio_abort(move |gs| {
            commands::queue_abort_packet(gs, &text).unwrap();
        });
        assert_one_frame("command path", &frames, &received, expected.as_bytes());
    }
}

/// A20: the untimed operator ABORT now carries a real header stamp (a 6 B
/// varint for today's UTC instead of 1 B for 0). Its frame is still one byte
/// shorter than the known-UTC ABORT with the same stamp (its marker lacks the
/// `K`), which every slot budget already covers; only the timestamp field
/// grows. Printed: the radio frames before (header 0) and after.
#[test]
fn a_stamped_untimed_abort_is_never_larger_than_a_known_utc_abort() {
    use crate::manual_abort_intent::WirePolicy;
    use crate::network_stamp::Stamp;
    crate::telemetry_schema::initialize().unwrap();
    let router = Router::new_with_clock(RouterConfig::new([]).with_sender("GS"), Box::new(|| 0));
    let packed = |wire: WirePolicy| {
        // The same (widest) nonce for every form: only the stamp and the
        // marker differ.
        let packet = commands::manual_abort_packet(&router, wire)
            .unwrap()
            .with_nonce(16_383);
        sedsnet::wire_format::pack_packet(&packet).len()
    };
    for stamp in [
        Stamp::new(0, 1_800_000_000_000),
        Stamp::new(7, 1_800_000_000_000),
        Stamp::new(u16::MAX - 1, crate::network_stamp::MAX_KEYED_MS - 1),
    ] {
        let untimed = packed(WirePolicy::Untimed(stamp));
        let known = packed(WirePolicy::KnownUtc(stamp));
        assert_eq!(untimed + 1, known, "{stamp:?}");
    }
    let before = packed(WirePolicy::UNTIMED);
    let after = packed(WirePolicy::Untimed(Stamp::new(0, 1_800_000_000_000)));
    let known = packed(WirePolicy::KnownUtc(Stamp::new(0, 1_800_000_000_000)));
    assert_eq!(after, before + 5, "0 (1 B) -> today's UTC ms (6 B)");
    let radio = |wire: WirePolicy| {
        let (frames, received) = radio_abort(move |gs| {
            commands::queue_manual_abort_wire_receipted(gs, wire).unwrap();
        });
        let marker = match wire {
            WirePolicy::Untimed(_) => commands::MANUAL_ABORT_PREFIX.to_string(),
            WirePolicy::KnownUtc(_) => format!("{}K", commands::MANUAL_ABORT_PREFIX),
        };
        assert!(received.iter().any(|p| p == marker.as_bytes()));
        frames.iter().map(Vec::len).max().unwrap()
    };
    let (radio_before, radio_after) = (
        radio(WirePolicy::UNTIMED),
        radio(WirePolicy::Untimed(Stamp::new(0, 1_800_000_000_000))),
    );
    let radio_known = radio(WirePolicy::KnownUtc(Stamp::new(0, 1_800_000_000_000)));
    eprintln!(
        "untimed ABORT SDK frame {before} B -> {after} B (known UTC {known} B); radio frame {radio_before} B -> {radio_after} B (known UTC {radio_known} B, limit {})",
        crate::RADIO_SIDE_MAX_FRAME_BYTES
    );
    assert!(radio_after <= crate::RADIO_SIDE_MAX_FRAME_BYTES);
}
