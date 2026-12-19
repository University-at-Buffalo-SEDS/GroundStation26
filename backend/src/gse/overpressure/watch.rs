//! Overpressure protection on a thread of its own. Its samples come straight
//! from the router's receive handler: the telemetry worker that feeds the
//! runtime waits for the GSE lock and for the recorder, and both wait for the
//! disk.
use super::*;
use sedsnet::packet::Packet;
use std::collections::VecDeque;
use std::sync::{
    Condvar,
    atomic::{AtomicBool, Ordering},
};
use std::time::Duration;

/// Readings not judged yet. A valve board sends 50 a second.
const MAX_WAITING: usize = 256;
/// How often the main-valve window is checked between readings.
const PERIOD: Duration = Duration::from_millis(20);

#[derive(Default)]
pub(super) struct Watch {
    running: AtomicBool,
    inbox: Mutex<Inbox>,
    received: Condvar,
}
#[derive(Default)]
struct Inbox {
    packets: VecDeque<Packet>,
    /// A reading taken from `packets` while a Launch was being saved.
    held: Option<Sample>,
    last_source: Option<Stamp>,
}
impl Watch {
    /// The next reading, as `observe_valve_pressure_ingress` would admit it.
    pub(super) fn next(&self, state: &AppState, published: &Published) -> Option<Sample> {
        loop {
            let packet = {
                let mut inbox = leaf(&self.inbox);
                if let Some(sample) = inbox.held.take() {
                    return Some(sample);
                }
                inbox.packets.pop_front()?
            };
            // Resolving the sender and the network time waits for the SDK only.
            if state.board_from_network_sender(packet.sender())
                != Some(crate::types::Board::ValveBoard)
            {
                continue;
            }
            let Ok(source_ms) = i64::try_from(packet.timestamp()) else {
                continue;
            };
            let Some(value) = crate::telemetry_task::valve_pressure_psi(&packet) else {
                continue;
            };
            let receipt = ValveReceipt {
                network_ms: crate::network_stamp::receipt_ms_for_packet(
                    &packet,
                    crate::telemetry_task::displayed_network_utc_ms(),
                ),
                source_epoch: packet.time_epoch(),
                monotonic_at: Instant::now(),
                simulation_ms: crate::simulation_clock_ms(),
            };
            if receipt.network_ms < 0 {
                continue;
            }
            let mut inbox = leaf(&self.inbox);
            let source = Stamp::new(receipt.source_epoch, source_ms);
            if inbox.last_source.is_some_and(|last| {
                source < last
                    && (source.ms < crate::network_stamp::UTC_2020_MS
                        || last.ms < crate::network_stamp::UTC_2020_MS)
            }) {
                // A backwards capture is never fresh evidence.
                inbox.last_source = None;
                continue;
            }
            if let Some(at_ms) = scalar_capture_at(
                published.clock,
                published.now(),
                Some(source_ms),
                receipt,
                &mut inbox.last_source,
            ) {
                return Some(Sample { value, at_ms });
            }
        }
    }
    pub(super) fn running(&self) -> bool {
        self.running.load(Ordering::Acquire)
    }
    pub(super) fn put_back(&self, sample: Sample) {
        leaf(&self.inbox).held = Some(sample);
    }
}

/// A packet as the router's receive handler hands it over. RAM only.
pub(crate) fn receive(state: &AppState, packet: &Packet) {
    let watch = &state.gse.overpressure.0.watch;
    if !crate::telemetry_schema::is_ox_tank_pressure(packet.data_type())
        || !watch.running.load(Ordering::Acquire)
    {
        return;
    }
    let mut inbox = leaf(&watch.inbox);
    if inbox.packets.len() >= MAX_WAITING {
        inbox.packets.pop_front();
    }
    inbox.packets.push_back(packet.clone());
    drop(inbox);
    watch.received.notify_one();
}

/// Steps the settling thread finished (tests).
#[cfg(test)]
pub(crate) static SETTLED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
/// The next settlement panics (tests).
#[cfg(test)]
pub(crate) static PANIC_NEXT_SETTLE: AtomicBool = AtomicBool::new(false);

/// The thread, until the station shuts down.
pub(crate) fn spawn(state: Arc<AppState>) -> std::io::Result<std::thread::JoinHandle<()>> {
    // The runtime and the operator are told by a thread that may wait.
    let (unsettled, settling) = std::sync::mpsc::channel::<Sent>();
    let settled = state.clone();
    crate::runtime_mode::spawn_thread("overpressure_record", move || {
        for sent in settling {
            // A failed settlement must not cost the next one.
            if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| sent.settle(&settled)))
                .is_err()
            {
                log::error!("An overpressure step could not be settled; later ones still are");
            }
            #[cfg(test)]
            SETTLED.fetch_add(1, Ordering::AcqRel);
        }
    })?;
    state
        .gse
        .overpressure
        .0
        .watch
        .running
        .store(true, Ordering::Release);
    crate::runtime_mode::spawn_thread("overpressure", move || {
        let protection = state.gse.overpressure.clone();
        let watch = &protection.0.watch;
        while !state.shutdown_requested.load(Ordering::Acquire) {
            // A recorder that could not be started is tried again.
            state.gse.abort.start();
            evaluate_without_waiting(&state, |sent| {
                let _ = unsettled.send(sent);
            });
            let inbox = leaf(&watch.inbox);
            if inbox.packets.is_empty() {
                let _ = watch.received.wait_timeout(inbox, PERIOD);
            }
        }
    })
}

/// The watch's own receive path (not the telemetry worker) takes a Valve
/// Board's learned steady clock lag out of tank pressure ages, and a stream
/// that stops still degrades protection. Synthetic data only.
#[cfg(test)]
mod tests {
    use super::*;

    /// Network time now and its epoch, as the receipt reads it.
    fn network_now() -> (i64, u16) {
        crate::telemetry_task::network_time_router()
            .and_then(|router| router.network_time_ms_with_epoch())
            .map(|(ms, epoch)| (ms as i64, epoch))
            .unwrap_or_else(|| (crate::telemetry_task::displayed_network_utc_ms(), 0))
    }

    fn tank_packet(behind_ms: i64, last: &mut i64) -> Packet {
        // Each stamp distinct: the watch drops a repeated capture.
        let (mut now, mut epoch) = network_now();
        while now - behind_ms <= *last {
            std::thread::sleep(Duration::from_millis(1));
            (now, epoch) = network_now();
        }
        *last = now - behind_ms;
        Packet::new(
            crate::telemetry_schema::data_type(crate::telemetry_schema::OX_TANK_PRESSURE),
            &[crate::telemetry_schema::endpoint("GROUND_STATION")],
            crate::types::Board::ValveBoard.sender_id(),
            u64::try_from(*last).unwrap(),
            std::sync::Arc::from(300.0f32.to_le_bytes().to_vec()),
        )
        .unwrap()
        .with_time_epoch(epoch)
    }

    #[tokio::test]
    async fn the_watch_applies_a_steady_valve_board_lag_and_a_stopped_stream_still_degrades() {
        let (state, _sent, _peer) = crate::gse::tests::button_test_state().await;
        let t = Thresholds {
            relief_psi: 850.0,
            abort_psi: 950.0,
            pilot_ms: 1_000,
        };
        let published = Published {
            clock: Instant::now() - Duration::from_secs(60),
            test_now_ms: None,
            sample: None,
            thresholds: t,
        };
        let watch = Watch::default();
        let lags = crate::network_stamp::board_lag::isolate_for_test(0);
        let mut monitor = Monitor::default();
        let (mut last_stamp, mut last_at) = (0, 0);
        // 50 Hz for 12 s of the lag table's clock; the board 2.5 s behind.
        for step in 0..600u64 {
            let now = 10_000 + step * 20;
            lags.set_now_ms(step * 20);
            leaf(&watch.inbox)
                .packets
                .push_back(tank_packet(2_500, &mut last_stamp));
            let sample = watch.next(&state, &published).expect("admitted");
            let age = published.now().saturating_sub(sample.at_ms);
            if step * 20 < 10_000 {
                assert!(age >= 2_500, "not learned yet at {step}: {age} ms");
            } else {
                assert!(
                    age <= 200,
                    "the learned lag is taken out at {step}: {age} ms"
                );
            }
            // The monitor on the synthetic clock, with the age the watch gave.
            last_at = now - age;
            monitor.observe(
                Some(Sample {
                    value: sample.value,
                    at_ms: last_at,
                }),
                now,
                &t,
            );
        }
        assert_eq!(
            monitor.degraded(10_000 + 600 * 20),
            None,
            "live data is fresh"
        );
        // The stream stops: about 2.1 s after the last sample protection degrades.
        monitor.observe(None, last_at + 2_100, &t);
        let why = monitor.degraded(last_at + 2_100).unwrap_or_default();
        assert!(
            why.contains("no fresh tank pressure reading"),
            "a stopped stream still degrades: {why}"
        );
    }
}
