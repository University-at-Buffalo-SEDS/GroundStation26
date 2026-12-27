//! The ground-board harness over real SEDSnet pending rows: GS with RF on
//! the radio and GB on the umbilical (review rounds 6 to 11).
use super::*;

/// What `ground_board_run` saw.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct GbRun {
    /// ABORTs (distinct packet ids) GB got after it came back.
    pub(super) after: usize,
    /// ABORTs (distinct packet ids) GB got in all.
    pub(super) total: usize,
    /// The most re-sends counted.
    pub(super) most: u32,
    /// Still armed at the end.
    pub(super) armed: bool,
}

/// `ground_board_beside_another_abort`; with `hold_abort` GB's umbilical
/// side holds the newest ABORT queued while GB is away and writes it on
/// GB's return, as the radio worker's away handling does
/// (telemetry_task/radio_io/away_drops.rs). With `link_presence` GB counts
/// as present while its link is up (its own telemetry), not only while the
/// station holds a fresh discovery route to it. `readback_ms` u64::MAX: GB
/// never reads back Aborted.
pub(super) fn ground_board_run(
    gb_silent_before_ms: u64,
    second: Option<(Second, u64)>,
    gb_back_ms: u64,
    pilot_due_ms: Option<u64>,
    readback_ms: u64,
    hold_abort: bool,
    link_presence: bool,
) -> GbRun {
    gb_case(GbCase {
        silent_before_ms: gb_silent_before_ms,
        second,
        back_ms: gb_back_ms,
        pilot_due_ms,
        readback_ms,
        hold_abort,
        link_presence,
        ..GbCase::default()
    })
}

/// `ground_board_run`'s arguments, with further GB absences and a window in
/// which frames to GB are lost while GB is still heard.
#[derive(Clone, Default)]
pub(super) struct GbCase {
    pub(super) silent_before_ms: u64,
    pub(super) second: Option<(Second, u64)>,
    pub(super) back_ms: u64,
    pub(super) pilot_due_ms: Option<u64>,
    pub(super) readback_ms: u64,
    pub(super) hold_abort: bool,
    pub(super) link_presence: bool,
    /// Further absences (from, to) after the press, both directions.
    pub(super) away: Vec<(u64, u64)>,
    /// Frames to GB lost (from, to) after the press; GB still heard.
    pub(super) deaf: Option<(u64, u64)>,
    /// The press is a station-generated Stop (`mark_automatic`).
    pub(super) automatic: bool,
}

pub(super) fn gb_case(case: GbCase) -> GbRun {
    let GbCase {
        silent_before_ms: gb_silent_before_ms,
        second,
        back_ms: gb_back_ms,
        pilot_due_ms,
        readback_ms,
        hold_abort,
        link_presence,
        away,
        deaf,
        automatic,
    } = case;
    let _serial = crate::RUNTIME_TUNING_TEST_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let previous = sedsnet::config::runtime_tuning_config();
    sedsnet::config::set_runtime_tuning_config(crate::network_delivery_tuning()).unwrap();
    crate::telemetry_schema::initialize().unwrap();
    let now = Arc::new(AtomicU64::new(1_000));
    let clock = |n: &Arc<AtomicU64>| {
        let n = n.clone();
        Box::new(move || n.load(Ordering::Relaxed)) as Box<dyn sedsnet::router::Clock + Send + Sync>
    };
    let abort = crate::telemetry_schema::data_type("ABORT");
    let gb_got: Arc<Mutex<Vec<(u64, u64)>>> = Default::default();
    let board = |name: &str, got: Option<Arc<Mutex<Vec<(u64, u64)>>>>| {
        let at = now.clone();
        Arc::new(Router::new_with_clock(
            RouterConfig::new([EndpointHandler::new_packet_handler(
                crate::telemetry_schema::endpoint("ABORT"),
                move |p| {
                    if let Some(got) = got.as_ref()
                        && p.data_type() == abort
                    {
                        got.lock()
                            .unwrap()
                            .push((at.load(Ordering::Relaxed), p.packet_id()));
                    }
                    Ok(())
                },
            )])
            .with_sender(name),
            clock(&now),
        ))
    };
    let gs = Arc::new(Router::new_with_clock(
        RouterConfig::new([]).with_sender("GS"),
        clock(&now),
    ));
    let (rf, gb) = (board("RF", None), board("GB", Some(gb_got.clone())));
    type Wire = Arc<Mutex<Vec<Vec<u8>>>>;
    let (to_rf, rf_to_gs, to_gb, gb_to_gs): (Wire, Wire, Wire, Wire) = Default::default();
    let link: crate::comms_config::CommsLinkConfig =
        serde_json::from_value(serde_json::json!({"interface": "serial", "port": "/dev/test-radio", "protocol": "raw_uart"})).unwrap();
    let tx = |w: &Wire| {
        let w = w.clone();
        move |b: &[u8]| {
            w.lock().unwrap().push(b.to_vec());
            Ok(())
        }
    };
    let gs_radio = gs.add_side_packed_with_options(
        "rocket_comms",
        tx(&to_rf),
        crate::rocket_router_side_options(&link, false),
    );
    let rf_side = rf.add_side_packed_with_options(
        "radio",
        tx(&rf_to_gs),
        crate::rocket_router_side_options(&link, false),
    );
    let gs_umbilical = gs.add_side_packed("umbilical_comms", tx(&to_gb));
    let gb_side = gb.add_side_packed("umbilical", tx(&gb_to_gs));
    let start = now.load(Ordering::Relaxed);
    let press_at = start + 2_000 + gb_silent_before_ms;
    let gb_silent = (start + 2_000, press_at + gb_back_ms);
    let held: Mutex<Option<Vec<u8>>> = Mutex::new(None);
    let held_written: Mutex<Vec<u64>> = Mutex::new(Vec::new());
    let up_at = |t: u64| {
        (t < gb_silent.0 || t >= gb_silent.1)
            && !away
                .iter()
                .any(|(from, to)| t >= press_at + from && t < press_at + to)
    };
    let deaf_at = |t: u64| deaf.is_some_and(|(from, to)| t >= press_at + from && t < press_at + to);
    let end = away
        .iter()
        .map(|(_, to)| *to)
        .chain(deaf.map(|(_, to)| to))
        .fold(gb_back_ms, u64::max);
    let is_abort = |b: &[u8]| {
        sedsnet::wire_format::unpack_packet(b).is_ok_and(|packet| packet.data_type() == abort)
    };
    let pump = |steps: usize| {
        for _ in 0..steps {
            now.fetch_add(10, Ordering::Relaxed);
            let t = now.load(Ordering::Relaxed);
            let rf_up = t < press_at;
            let gb_up = up_at(t);
            for r in [&gs, &rf, &gb] {
                let _ = r.poll_discovery();
                let _ = r.process_all_queues();
            }
            for b in std::mem::take(&mut *to_rf.lock().unwrap()) {
                if rf_up {
                    let _ = rf.rx_packed_from_side(&b, rf_side);
                }
            }
            for b in std::mem::take(&mut *rf_to_gs.lock().unwrap()) {
                if rf_up {
                    let _ = gs.rx_packed_from_side(&b, gs_radio);
                }
            }
            if gb_up && let Some(b) = held.lock().unwrap().take() {
                // As away_drops: the held ABORT is written on the return.
                if let Ok(packet) = sedsnet::wire_format::unpack_packet(&b) {
                    held_written.lock().unwrap().push(packet.packet_id());
                }
                let _ = gb.rx_packed_from_side(&b, gb_side);
            }
            for b in std::mem::take(&mut *to_gb.lock().unwrap()) {
                if gb_up && deaf_at(t) {
                    continue;
                }
                if gb_up {
                    let _ = gb.rx_packed_from_side(&b, gb_side);
                } else if hold_abort && is_abort(&b) {
                    *held.lock().unwrap() = Some(b);
                }
            }
            for b in std::mem::take(&mut *gb_to_gs.lock().unwrap()) {
                if gb_up {
                    let _ = gs.rx_packed_from_side(&b, gs_umbilical);
                }
            }
        }
    };
    // GB counts as present only while the station hears it (a fresh route).
    let gb_heard = |router: &Router| {
        let ttl = sedsnet::discovery::DISCOVERY_ROUTE_TTL_MS;
        router.export_topology().routes.iter().any(|route| {
            route.age_ms <= ttl
                && route
                    .announcers
                    .iter()
                    .any(|peer| peer.age_ms <= ttl && peer.sender_id == "GB")
        })
    };
    for r in [&gs, &rf, &gb] {
        r.announce_discovery().unwrap();
    }
    pump(100);
    while now.load(Ordering::Relaxed) < press_at {
        pump(10);
    }
    const GB_BIT: u8 = 0b10_0000;
    let resender = AbortResend::default();
    let mark = av_bay_routed_now(&gs);
    let (press, _, _) =
        crate::telemetry_task::queue_manual_abort_wire_receipted(&gs, WirePolicy::Untimed).unwrap();
    // As the publisher: transmitted, its owners read, then armed and noted.
    let _ = gs.process_all_queues();
    let sent = |id: u64| crate::manual_abort_utc::PressSent {
        packet_id: id,
        owners: gs
            .export_reliable_pending_stats()
            .iter()
            .find(|row| row.packet_id == id)
            .map(|row| row.pending_destinations.clone()),
    };
    let press_sent = sent(press);
    arm_now(&resender, mark);
    if automatic {
        resender.mark_automatic(1);
    }
    resender.note_press_packet(1, &gs, &press_sent);
    let mut second = second;
    let mut most = 0;
    while now.load(Ordering::Relaxed) < press_at + end + 15_000 {
        pump(5);
        let t = now.load(Ordering::Relaxed);
        let written = std::mem::take(&mut *held_written.lock().unwrap());
        resender.note_held_aborts_written(gs_umbilical, written);
        if let Some((owner, at)) = second
            && t >= press_at + at
        {
            second = None;
            let (id, _, _) =
                crate::telemetry_task::queue_manual_abort_wire_receipted(&gs, WirePolicy::Untimed)
                    .unwrap();
            let _ = gs.process_all_queues();
            if owner == Second::Own {
                resender.note_press_packet(1, &gs, &sent(id));
            }
        }
        let got = gb_got
            .lock()
            .unwrap()
            .first()
            .is_some_and(|(at, _)| t >= at.saturating_add(readback_ms));
        let heard = if link_presence {
            up_at(t)
        } else {
            gb_heard(&gs)
        };
        let (owed, unheard) = match (got, heard) {
            (true, _) => (0, 0),
            (false, true) => (GB_BIT, 0),
            (false, false) => (0, GB_BIT),
        };
        resender.step(
            &gs,
            Observation {
                pilot_due: pilot_due_ms.is_some_and(|due| t >= press_at + due),
                ..observation(t, owed, unheard)
            },
        );
        most = most.max(resender.active_resends().unwrap_or(0));
    }
    sedsnet::config::set_runtime_tuning_config(previous).unwrap();
    let back = press_at + gb_back_ms;
    let got = gb_got.lock().unwrap();
    let ids = |from: u64| {
        got.iter()
            .filter(|(at, _)| *at >= from)
            .map(|(_, id)| *id)
            .collect::<std::collections::BTreeSet<_>>()
            .len()
    };
    GbRun {
        after: ids(back),
        total: ids(0),
        most,
        armed: resender.active_resends().is_some(),
    }
}
