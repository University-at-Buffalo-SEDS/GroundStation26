//! Bounded position/optional signal-strength snapshots for antenna alignment.
//! Reads GPSD only when explicitly configured; never queries radio AT mode.
use crate::types::TelemetryRow;
use serde::{Deserialize, Serialize};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[path = "antenna_positions.rs"]
pub(crate) mod positions;

const FIX_FRESH_MS: u64 = 15_000;
const UTC_FLOOR_MS: u64 = 946_684_800_000; // 2000-01-01 UTC
const RSSI_FRESH_MS: u64 = 3_000;
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AltitudeReference {
    MeanSeaLevel,
    Ellipsoid,
    Unknown,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Fix {
    pub latitude: f64,
    pub longitude: f64,
    pub altitude_m: Option<f64>,
    pub altitude_reference: AltitudeReference,
    pub accuracy_m: Option<f64>,
    pub geoid_separation_m: Option<f64>,
    pub age_ms: u64,
    pub stale: bool,
    pub source: String,
    /// Static administrator-saved fallback, not a live GPS solution.
    #[serde(default)]
    pub manual: bool,
}
impl Fix {
    fn valid(&self) -> bool {
        crate::geo_valid::valid_lat_lon(self.latitude, self.longitude)
            && self.altitude_m.is_none_or(f64::is_finite)
            && self.accuracy_m.is_none_or(|v| v.is_finite() && v >= 0.0)
            && self.geoid_separation_m.is_none_or(f64::is_finite)
    }
}
#[derive(Clone, Debug, Serialize)]
pub struct SignalStrength {
    pub value: f64,
    pub unit: &'static str,
    pub source: String,
    pub age_ms: u64,
}
#[derive(Clone, Serialize)]
pub struct Snapshot {
    /// The rocket's live GPS fix, or the administrator's manual rocket
    /// position per the saved `rocket_mode` (`manual: true`, `source`
    /// "Saved rocket (…)"); `age_ms` is the fix's age (0 for manual).
    pub rocket: Option<Fix>,
    pub ground_station: Option<Fix>,
    pub rrls: Option<Fix>,
    /// The saved pad position (static), when set.
    pub pad: Option<Fix>,
    pub rssi: Option<SignalStrength>,
    pub gpsd_configured: bool,
}
struct TimedFix {
    fix: Fix,
    received: Instant,
    received_model_ms: Option<u64>,
    publication_ms: Option<u64>,
    /// Time-base epoch of `publication_ms`: publications order by
    /// (epoch, timestamp).
    publication_epoch: u16,
}
impl TimedFix {
    fn snapshot(&self) -> Fix {
        self.snapshot_at(Instant::now(), crate::simulation_clock_ms())
    }
    fn snapshot_at(&self, wall: Instant, model_ms: Option<u64>) -> Fix {
        let elapsed = match (self.received_model_ms, model_ms) {
            (Some(received), Some(now)) if now >= received => now - received,
            // A model reset/lost clock cannot make an old sample young again.
            (Some(_), _) => u64::MAX,
            (None, _) => wall
                .saturating_duration_since(self.received)
                .as_millis()
                .min(u128::from(u64::MAX)) as u64,
        };
        let mut value = self.fix.clone();
        value.age_ms = value.age_ms.saturating_add(elapsed);
        value.stale = value.age_ms > FIX_FRESH_MS;
        value
    }
}
#[derive(Clone, Copy)]
struct NoFix {
    publication_ms: u64,
    publication_epoch: u16,
    network_utc_ms: Option<u64>,
}
fn comparable_publications(left: u64, right: u64) -> bool {
    // RF exposes no boot-session identity with these publications. Numeric
    // boot-relative order alone cannot distinguish delayed pre-reboot packets.
    left >= UTC_FLOOR_MS && right >= UTC_FLOOR_MS
}
impl NoFix {
    fn precedes(self, publication_ms: u64, epoch: u16) -> bool {
        if comparable_publications(self.publication_ms, publication_ms) {
            return (epoch, publication_ms) > (self.publication_epoch, self.publication_ms);
        }
        // RF can acquire GPS UTC after starting with a boot-relative clock.
        // Order that transition only against a known UTC receipt bound; never
        // subtract unlike publication domains or accept a delayed pre-loss fix.
        publication_ms >= UTC_FLOOR_MS
            && self
                .network_utc_ms
                .is_some_and(|now| now >= UTC_FLOOR_MS && publication_ms > now)
    }
}
#[derive(Default)]
struct Cache {
    rocket: [Option<TimedFix>; 2],
    rf_no_fix: Option<NoFix>,
    local: Option<TimedFix>,
    remote: Option<TimedFix>,
    signal: Option<(SignalStrength, Instant)>,
}
static CACHE: OnceLock<Mutex<Cache>> = OnceLock::new();
fn cache() -> &'static Mutex<Cache> {
    CACHE.get_or_init(|| Mutex::new(Cache::default()))
}

/// Publication age is comparable only when both timestamps are Unix UTC.
/// Boot-relative/unset source clocks retain receipt-age behavior; never subtract
/// them from the synchronized network epoch.
fn source_fix_age_ms(source_ms: Option<u64>, network_utc_ms: Option<u64>) -> Option<u64> {
    const FUTURE_SKEW_MS: u64 = 5_000;
    match (source_ms, network_utc_ms) {
        (Some(source), Some(now)) if source >= UTC_FLOOR_MS && now >= UTC_FLOOR_MS => {
            if source > now.saturating_add(FUTURE_SKEW_MS) {
                return None;
            }
            let age = now.saturating_sub(source);
            (age <= FIX_FRESH_MS).then_some(age)
        }
        _ => Some(0),
    }
}

/// Station network time at receipt in the source stamp's own time base, so
/// `now - source` is the fix's true age across network clock steps.
fn receipt_utc_ms(source: crate::network_stamp::Stamp) -> Option<u64> {
    crate::telemetry_task::recording_network_utc_ms()
        .map(|now| crate::network_stamp::receipt_ms_for(source, now))
        .and_then(|value| value.try_into().ok())
}

pub(crate) fn observe_source_gps(row: &TelemetryRow, source: crate::network_stamp::Stamp) {
    observe_at_epoch(
        row,
        u64::try_from(source.ms).ok(),
        source.epoch,
        receipt_utc_ms(source),
    );
}

/// A positive satellite count alone never establishes a receiver lock.
/// RF publishes zero when its satellite solution is absent or stale.
pub(crate) fn observe_source_satellites(
    sender: &str,
    count: u8,
    source: crate::network_stamp::Stamp,
) {
    let Ok(source_ms) = u64::try_from(source.ms) else {
        return;
    };
    observe_satellites_at_epoch(
        sender,
        count,
        source_ms,
        source.epoch,
        receipt_utc_ms(source),
    );
}
#[cfg(test)]
fn observe_satellites_at(sender: &str, count: u8, source_ms: u64, network_utc_ms: Option<u64>) {
    observe_satellites_at_epoch(sender, count, source_ms, 0, network_utc_ms);
}
fn observe_satellites_at_epoch(
    sender: &str,
    count: u8,
    source_ms: u64,
    epoch: u16,
    network_utc_ms: Option<u64>,
) {
    if sender != "RF" || count != 0 || source_fix_age_ms(Some(source_ms), network_utc_ms).is_none()
    {
        return;
    }
    let mut cache = cache().lock().unwrap();
    let older_than = |previous: u64, previous_epoch: u16| {
        comparable_publications(source_ms, previous)
            && (epoch, source_ms) < (previous_epoch, previous)
    };
    if cache.rocket[0]
        .as_ref()
        .and_then(|fix| fix.publication_ms.map(|ms| (ms, fix.publication_epoch)))
        .is_some_and(|(ms, e)| older_than(ms, e))
        || cache
            .rf_no_fix
            .is_some_and(|lost| older_than(lost.publication_ms, lost.publication_epoch))
    {
        return;
    }
    cache.rocket[0] = None;
    cache.rf_no_fix = Some(NoFix {
        publication_ms: source_ms,
        publication_epoch: epoch,
        network_utc_ms: network_utc_ms.filter(|now| *now >= UTC_FLOOR_MS),
    });
}

pub fn observe(row: &TelemetryRow) {
    observe_at_epoch(row, None, 0, None);
}

#[cfg(test)]
fn observe_at(row: &TelemetryRow, source_ms: Option<u64>, network_utc_ms: Option<u64>) {
    observe_at_epoch(row, source_ms, 0, network_utc_ms);
}

fn observe_at_epoch(
    row: &TelemetryRow,
    source_ms: Option<u64>,
    epoch: u16,
    network_utc_ms: Option<u64>,
) {
    // Rocket fixes: RF GPS_NAV (11 values), FC GPS_DATA, and RF GPS_DATA
    // from boards (and recordings) before GPS_NAV.
    if crate::gps_fix::is_rocket_gps_type(&row.data_type) {
        let index = match (row.sender_id.as_str(), row.data_type.as_str()) {
            ("RF", _) => 0,
            ("FC", crate::gps_fix::GPS_DATA) => 1,
            _ => return,
        };
        let Some(age_ms) = source_fix_age_ms(source_ms, network_utc_ms) else {
            return;
        };
        // GPS_DATA carries 3 values; GPS_NAV adds fix type and accuracies.
        // A GPS_NAV sample reporting no fix is ignored, a 2D fix has no
        // altitude, and h_acc (when known) becomes the fix accuracy.
        let gps = crate::gps_fix::GpsFix::from_values(&row.values);
        if !gps.has_fix() {
            return;
        }
        if let Some((latitude, longitude)) = gps.position() {
            let fix = Fix {
                latitude,
                longitude,
                altitude_m: gps.alt_m.filter(|_| gps.altitude_valid()).map(f64::from),
                altitude_reference: AltitudeReference::MeanSeaLevel,
                accuracy_m: gps.h_acc_m.map(f64::from),
                geoid_separation_m: None,
                age_ms,
                stale: false,
                source: row.sender_id.clone(),
                manual: false,
            };
            if fix.valid() {
                let mut cache = cache().lock().unwrap();
                if index == 0
                    && let Some(mut lost) = cache.rf_no_fix
                {
                    // Anchor a newly available UTC domain once. Repeated
                    // arrivals cannot move the fence and chase recovery forever.
                    if lost.network_utc_ms.is_none()
                        && source_ms.is_some_and(|source| {
                            source >= UTC_FLOOR_MS
                                && !comparable_publications(source, lost.publication_ms)
                        })
                        && network_utc_ms.is_some_and(|now| now >= UTC_FLOOR_MS)
                    {
                        lost.network_utc_ms = network_utc_ms;
                        cache.rf_no_fix = Some(lost);
                    }
                    if !source_ms.is_some_and(|source| lost.precedes(source, epoch)) {
                        return;
                    }
                }
                if index == 0
                    && source_ms.is_some_and(|source| {
                        cache.rocket[0]
                            .as_ref()
                            .and_then(|previous| {
                                previous
                                    .publication_ms
                                    .map(|ms| (ms, previous.publication_epoch))
                            })
                            .is_some_and(|(previous, previous_epoch)| {
                                comparable_publications(source, previous)
                                    && (epoch, source) < (previous_epoch, previous)
                            })
                    })
                {
                    return;
                }
                cache.rocket[index] = Some(TimedFix {
                    fix,
                    received: Instant::now(),
                    received_model_ms: crate::simulation_clock_ms(),
                    publication_ms: source_ms,
                    publication_epoch: epoch,
                });
            }
        }
    } else if matches!(
        row.data_type.as_str(),
        "RSSI_DBM" | "RFD_RSSI_DBM" | "RSSI" | "RFD_RSSI"
    ) && let Some(value) = row
        .values
        .first()
        .copied()
        .flatten()
        .map(f64::from)
        .filter(|v| v.is_finite())
    {
        let unit = if row.data_type.ends_with("_DBM") {
            "dBm"
        } else {
            "raw"
        };
        cache().lock().unwrap().signal = Some((
            SignalStrength {
                value,
                unit,
                source: row.sender_id.clone(),
                age_ms: 0,
            },
            Instant::now(),
        ));
    }
}
/// What this station tells the other one where it is: its live GPS fix, or
/// else its own administrator-saved position.
pub fn advertised_fix() -> Option<Fix> {
    // The saved-position store is process-wide; unit-test mesh ticks must not
    // pick up positions other tests saved (the codec has its own test).
    if cfg!(test) {
        return local_fix();
    }
    local_fix().filter(|fix| !fix.stale).or_else(|| {
        let (gs, rrls) = positions::fallbacks();
        if crate::rrls::is_rrls() { rrls } else { gs }
    })
}
pub fn local_fix() -> Option<Fix> {
    cache()
        .lock()
        .unwrap()
        .local
        .as_ref()
        .map(TimedFix::snapshot)
}
pub fn accept_remote_fix(mut fix: Fix) {
    if !fix.valid() || fix.age_ms > FIX_FRESH_MS {
        return;
    }
    fix.source = match (crate::rrls::is_rrls(), fix.manual) {
        (true, false) => "GroundStation GPS",
        (false, false) => "RRLS GPS",
        (true, true) => "GroundStation saved position (via radio)",
        (false, true) => "RRLS saved position (via radio)",
    }
    .to_string();
    cache().lock().unwrap().remote = Some(TimedFix {
        fix,
        received: Instant::now(),
        received_model_ms: None,
        publication_ms: None,
        publication_epoch: 0,
    });
}
pub fn snapshot() -> Snapshot {
    let cache = cache().lock().unwrap();
    let rocket = cache
        .rocket
        .iter()
        .flatten()
        .map(TimedFix::snapshot)
        .min_by_key(|fix| fix.age_ms);
    let local = cache.local.as_ref().map(TimedFix::snapshot);
    let remote = cache.remote.as_ref().map(TimedFix::snapshot);
    let (ground_station, rrls) = if crate::rrls::is_rrls() {
        (remote, local)
    } else {
        (local, remote)
    };
    let rssi = cache.signal.as_ref().and_then(|(value, received)| {
        let age = received.elapsed().as_millis() as u64;
        (age <= RSSI_FRESH_MS).then(|| {
            let mut v = value.clone();
            v.age_ms = age;
            v
        })
    });
    drop(cache);
    let (saved_gs, saved_rrls) = positions::fallbacks();
    let (manual_rocket, rocket_mode) = positions::rocket_manual();
    Snapshot {
        rocket: rocket_position(rocket, manual_rocket, rocket_mode),
        pad: positions::pad_fix(),
        ground_station: station_position(ground_station, saved_gs),
        rrls: station_position(rrls, saved_rrls),
        rssi,
        gpsd_configured: std::env::var_os("GS_GPSD_ADDR").is_some(),
    }
}

/// The served rocket position by mode: `gps` the live fix only; `manual`
/// the manual position only; `auto` a fresh live fix first, then the manual
/// position, then a stale fix. Display only (aiming, prediction, map,
/// watch): the launch GPS-lock check reads the live fix directly.
fn rocket_position(
    live: Option<Fix>,
    manual: Option<Fix>,
    mode: positions::RocketMode,
) -> Option<Fix> {
    match mode {
        positions::RocketMode::Gps => live,
        positions::RocketMode::Manual => manual,
        positions::RocketMode::Auto => live
            .as_ref()
            .filter(|f| !f.stale)
            .cloned()
            .or(manual)
            .or(live),
    }
}

/// Fresh station GPS wins; the administrator-saved position is only a fallback
/// for an absent or stale fix, and a stale fix is shown only when nothing is saved.
fn station_position(live: Option<Fix>, saved: Option<Fix>) -> Option<Fix> {
    live.as_ref()
        .filter(|f| !f.stale)
        .cloned()
        .or(saved)
        .or(live)
}

fn gpsd_fix(line: &[u8]) -> Option<Fix> {
    gpsd_fix_at(line, time::OffsetDateTime::now_utc())
}

fn gpsd_fix_at(line: &[u8], now: time::OffsetDateTime) -> Option<Fix> {
    let data: serde_json::Value = serde_json::from_slice(line).ok()?;
    if data.get("class")?.as_str()? != "TPV" || data.get("mode")?.as_u64()? < 2 {
        return None;
    }
    let number = |name| {
        data.get(name)
            .and_then(serde_json::Value::as_f64)
            .filter(|v| v.is_finite())
    };
    // A 2-D solution cannot establish antenna elevation, even if GPSD includes
    // an altitude retained from an earlier 3-D solution.
    let has_altitude = data.get("mode")?.as_u64()? >= 3;
    let msl = has_altitude.then(|| number("altMSL")).flatten();
    let hae = has_altitude.then(|| number("altHAE")).flatten();
    let age_ms = match data.get("time") {
        Some(value) => {
            let recorded = time::OffsetDateTime::parse(
                value.as_str()?,
                &time::format_description::well_known::Rfc3339,
            )
            .ok()?;
            let elapsed = (now - recorded).whole_milliseconds();
            // Reject old fixes and a clock mismatch; do not make them fresh
            // merely because GPSD just sent them again.
            if elapsed < -5_000 || elapsed > i128::from(FIX_FRESH_MS) {
                return None;
            }
            elapsed.max(0) as u64
        }
        None => 0,
    };
    let fix = Fix {
        latitude: number("lat")?,
        longitude: number("lon")?,
        altitude_m: msl.or(hae),
        altitude_reference: if msl.is_some() {
            AltitudeReference::MeanSeaLevel
        } else if hae.is_some() {
            AltitudeReference::Ellipsoid
        } else {
            AltitudeReference::Unknown
        },
        accuracy_m: match (number("epx"), number("epy")) {
            (Some(x), Some(y)) if x >= 0.0 && y >= 0.0 => Some(x.hypot(y)),
            _ => None,
        },
        geoid_separation_m: msl.zip(hae).map(|(m, h)| h - m),
        age_ms,
        stale: false,
        source: "Attached GPS".into(),
        manual: false,
    };
    fix.valid().then_some(fix)
}

/// GPSD is opt-in so an absent GPS cannot delay startup or existing comms.
pub fn start_gpsd(
    mut shutdown: tokio::sync::broadcast::Receiver<()>,
) -> Option<tokio::task::JoinHandle<()>> {
    let address = std::env::var("GS_GPSD_ADDR").ok()?;
    Some(tokio::spawn(async move {
        loop {
            let session = async {
                let mut socket = tokio::time::timeout(
                    Duration::from_secs(3),
                    tokio::net::TcpStream::connect(&address),
                )
                .await??;
                socket
                    .write_all(b"?WATCH={\"enable\":true,\"json\":true};\n")
                    .await?;
                let mut buffer = [0u8; 2048];
                let mut line = Vec::with_capacity(4096);
                loop {
                    let count =
                        tokio::time::timeout(Duration::from_secs(10), socket.read(&mut buffer))
                            .await??;
                    if count == 0 {
                        return Err::<(), anyhow::Error>(anyhow::anyhow!("GPSD disconnected"));
                    }
                    for &byte in &buffer[..count] {
                        if byte == b'\n' {
                            if let Some(fix) = gpsd_fix(&line) {
                                cache().lock().unwrap().local = Some(TimedFix {
                                    fix,
                                    received: Instant::now(),
                                    received_model_ms: None,
                                    publication_ms: None,
                                    publication_epoch: 0,
                                });
                            }
                            line.clear();
                        } else {
                            if line.len() >= 4096 {
                                anyhow::bail!("GPSD line exceeds bounded input buffer");
                            }
                            line.push(byte);
                        }
                    }
                }
            };
            tokio::select! {
                _=shutdown.recv()=>break,
                result=session=>{if let Err(error)=result {log::debug!("antenna GPSD session: {error}");}}
            }
            tokio::select! {_=shutdown.recv()=>break,_=tokio::time::sleep(Duration::from_secs(3))=>{}}
        }
    }))
}

// Fixed-size application-level RRLS position exchange. Age is relative, so
// different host UTC offsets cannot silently turn an old fix into a fresh one.
/// Version 1 is a live GPS fix; version 2 an administrator-saved position, so
/// a station with no GPS still shows where it is on the other station's map.
pub fn encode_position(fix: &Fix) -> Option<[u8; 38]> {
    if !fix.valid() || (!fix.manual && fix.age_ms > FIX_FRESH_MS) {
        return None;
    }
    let mut out = [0; 38];
    out[0] = if fix.manual { 2 } else { 1 };
    out[1..9].copy_from_slice(&fix.latitude.to_le_bytes());
    out[9..17].copy_from_slice(&fix.longitude.to_le_bytes());
    out[17..25].copy_from_slice(&fix.altitude_m.unwrap_or(f64::NAN).to_le_bytes());
    out[25] = match fix.altitude_reference {
        AltitudeReference::Unknown => 0,
        AltitudeReference::MeanSeaLevel => 1,
        AltitudeReference::Ellipsoid => 2,
    };
    out[26..30].copy_from_slice(&(fix.accuracy_m.unwrap_or(f64::NAN) as f32).to_le_bytes());
    out[30..34].copy_from_slice(&(fix.geoid_separation_m.unwrap_or(f64::NAN) as f32).to_le_bytes());
    out[34..38].copy_from_slice(&(if fix.manual { 0 } else { fix.age_ms } as u32).to_le_bytes());
    Some(out)
}
pub fn decode_position(data: &[u8]) -> Option<Fix> {
    if data.len() != 38 || !matches!(data[0], 1 | 2) {
        return None;
    }
    let f64_at = |i| Some(f64::from_le_bytes(data.get(i..i + 8)?.try_into().ok()?));
    let f32_at = |i| Some(f32::from_le_bytes(data.get(i..i + 4)?.try_into().ok()?) as f64);
    let fix = Fix {
        latitude: f64_at(1)?,
        longitude: f64_at(9)?,
        altitude_m: f64_at(17).filter(|v| v.is_finite()),
        altitude_reference: match data[25] {
            0 => AltitudeReference::Unknown,
            1 => AltitudeReference::MeanSeaLevel,
            2 => AltitudeReference::Ellipsoid,
            _ => return None,
        },
        accuracy_m: f32_at(26).filter(|v| v.is_finite()),
        geoid_separation_m: f32_at(30).filter(|v| v.is_finite()),
        age_ms: u32::from_le_bytes(data[34..38].try_into().ok()?) as u64,
        stale: false,
        source: "Radio GPS".into(),
        manual: data[0] == 2,
    };
    (fix.valid() && fix.age_ms <= FIX_FRESH_MS).then_some(fix)
}
/// RF only emits GPS_NAV (GPS_DATA before it) when it has a fix. FC's GPS_DATA contains
/// filtered/relative coordinates and cannot prove a current receiver lock.
pub fn rocket_launch_fix_locked() -> bool {
    cache().lock().unwrap().rocket[0]
        .as_ref()
        .is_some_and(|value| {
            let fix = value.snapshot();
            fix.valid() && !fix.stale && fix.altitude_m.is_some()
        })
}

#[cfg(test)]
pub(crate) fn clear_rocket_fix_for_test() {
    let mut cache = cache().lock().unwrap();
    cache.rocket[0] = None;
    cache.rf_no_fix = None;
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn gpsd_rejects_missing_invalid_and_no_fix_and_preserves_altitude_reference() {
        assert!(gpsd_fix(br#"{"class":"TPV","mode":1,"lat":0,"lon":0}"#).is_none());
        assert!(gpsd_fix(br#"{"class":"TPV","mode":3,"lat":91,"lon":0}"#).is_none());
        let fix=gpsd_fix(br#"{"class":"TPV","mode":3,"lat":43,"lon":-78,"altMSL":150,"altHAE":180,"epx":3,"epy":4}"#).unwrap();
        assert_eq!(fix.altitude_m, Some(150.0));
        assert_eq!(fix.geoid_separation_m, Some(30.0));
        assert_eq!(fix.accuracy_m, Some(5.0));
        let fix = gpsd_fix(br#"{"class":"TPV","mode":2,"lat":43,"lon":-78}"#).unwrap();
        assert_eq!(fix.altitude_m, None);
        assert_eq!(fix.altitude_reference, AltitudeReference::Unknown);
    }
    #[test]
    fn gpsd_preserves_fix_age_and_ignores_altitude_without_a_3d_solution() {
        let now = time::macros::datetime!(2026-10-15 12:00 UTC);
        let sample = br#"{"class":"TPV","mode":2,"lat":43,"lon":-78,"altMSL":150,"altHAE":180,"time":"2026-10-15T11:59:55Z"}"#;
        let fix = gpsd_fix_at(sample, now).unwrap();
        assert_eq!(fix.age_ms, 5_000);
        assert_eq!(fix.altitude_m, None);
        assert_eq!(fix.geoid_separation_m, None);
        assert_eq!(fix.altitude_reference, AltitudeReference::Unknown);
        assert!(gpsd_fix_at(sample, now + time::Duration::seconds(11)).is_none());
        assert!(gpsd_fix_at(sample, now - time::Duration::seconds(11)).is_none());
        let timed = TimedFix {
            fix,
            received: Instant::now() - Duration::from_secs(11),
            received_model_ms: None,
            publication_ms: None,
            publication_epoch: 0,
        };
        assert!(timed.snapshot().stale);
    }
    #[test]
    fn network_gps_publication_age_requires_comparable_utc_and_preserves_remaining_life() {
        let now = 1_767_225_600_000;
        assert_eq!(source_fix_age_ms(Some(now - 15_001), Some(now)), None);
        assert_eq!(
            source_fix_age_ms(Some(now - 15_000), Some(now)),
            Some(15_000)
        );
        assert_eq!(source_fix_age_ms(Some(now - 1_200), Some(now)), Some(1_200));
        assert_eq!(source_fix_age_ms(Some(now + 5_001), Some(now)), None);
        assert_eq!(source_fix_age_ms(Some(now + 5_000), Some(now)), Some(0));
        assert_eq!(source_fix_age_ms(Some(123), Some(now)), Some(0));
        assert_eq!(source_fix_age_ms(Some(now), None), Some(0));
        assert_eq!(source_fix_age_ms(None, Some(now)), Some(0));
    }
    #[test]
    fn rocket_position_follows_the_mode_and_live_gps_wins_in_auto() {
        use positions::RocketMode;
        let fix = |lat: f64, stale: bool, manual: bool| Fix {
            latitude: lat,
            longitude: -102.0,
            altitude_m: None,
            altitude_reference: AltitudeReference::Unknown,
            accuracy_m: None,
            geoid_separation_m: None,
            age_ms: if stale { 20_000 } else { 100 },
            stale,
            source: if manual {
                "Saved rocket (manual)"
            } else {
                "RF GPS"
            }
            .into(),
            manual,
        };
        let pick = |live: &Option<Fix>, manual: &Option<Fix>, mode| {
            rocket_position(live.clone(), manual.clone(), mode).map(|f| (f.latitude, f.manual))
        };
        let fresh = Some(fix(1.0, false, false));
        let stale = Some(fix(2.0, true, false));
        let manual = Some(fix(3.0, false, true));
        // Auto: live GPS as soon as it is fresh, the manual position without
        // a fix or data, a stale fix only when nothing is saved.
        assert_eq!(pick(&fresh, &manual, RocketMode::Auto), Some((1.0, false)));
        assert_eq!(pick(&stale, &manual, RocketMode::Auto), Some((3.0, true)));
        assert_eq!(pick(&None, &manual, RocketMode::Auto), Some((3.0, true)));
        assert_eq!(pick(&stale, &None, RocketMode::Auto), Some((2.0, false)));
        // Manual only, GPS only.
        assert_eq!(pick(&fresh, &manual, RocketMode::Manual), Some((3.0, true)));
        assert_eq!(pick(&fresh, &None, RocketMode::Manual), None);
        assert_eq!(pick(&None, &manual, RocketMode::Gps), None);
        assert_eq!(pick(&stale, &manual, RocketMode::Gps), Some((2.0, false)));
    }
    #[test]
    fn rocket_fix_ages_in_model_time_without_wall_acceleration_or_reset_revival() {
        let wall = Instant::now();
        let fix = gpsd_fix(br#"{"class":"TPV","mode":3,"lat":43,"lon":-78,"altMSL":150}"#).unwrap();
        let mut timed = TimedFix {
            fix,
            received: wall,
            received_model_ms: Some(1000),
            publication_ms: None,
            publication_epoch: 0,
        };
        timed.fix.age_ms = 1200;
        assert_eq!(
            timed
                .snapshot_at(wall + Duration::from_secs(600), Some(1000))
                .age_ms,
            1200
        );
        assert!(
            !timed
                .snapshot_at(wall + Duration::from_secs(600), Some(14_800))
                .stale
        );
        assert!(timed.snapshot_at(wall, Some(14_801)).stale);
        assert!(timed.snapshot_at(wall, Some(999)).stale);
        assert!(timed.snapshot_at(wall, None).stale);
        timed.received_model_ms = None;
        assert_eq!(
            timed
                .snapshot_at(wall + Duration::from_millis(500), Some(99_000))
                .age_ms,
            1700
        );
    }
    #[test]
    fn delayed_gps_does_not_establish_or_replace_live_receiver_lock() {
        const CHILD: &str = "GS_ANTENNA_SOURCE_AGE_TEST_CHILD";
        const NAME: &str =
            "antenna::tests::delayed_gps_does_not_establish_or_replace_live_receiver_lock";
        if std::env::var_os(CHILD).is_none() {
            let result = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", NAME, "--nocapture", "--test-threads=1"])
                .env(CHILD, "1")
                .env_remove("GS_SIM_CLOCK_FILE")
                .output()
                .unwrap();
            assert!(
                result.status.success(),
                "{}{}",
                String::from_utf8_lossy(&result.stdout),
                String::from_utf8_lossy(&result.stderr)
            );
            return;
        }
        clear_rocket_fix_for_test();
        let now = 1_767_225_600_000;
        let mut row = TelemetryRow {
            timestamp_ms: now as i64,
            data_type: "GPS_DATA".into(),
            sender_id: "RF".into(),
            values: vec![Some(43.0), Some(-78.0), Some(150.0)],
            over_range: 0,
            over_range_low: 0,
        };
        observe_at(&row, Some(now - 15_001), Some(now));
        assert!(cache().lock().unwrap().rocket[0].is_none());
        observe_at(&row, Some(now - 1_200), Some(now));
        row.values[0] = Some(44.0);
        observe_at(&row, Some(now - 15_001), Some(now));
        let locked = cache().lock().unwrap();
        let value = locked.rocket[0].as_ref().unwrap().snapshot();
        assert_eq!(value.latitude, 43.0);
        assert!(value.age_ms >= 1200 && value.age_ms < 2000);
        assert_eq!(value.accuracy_m, None, "GPS_DATA rows carry no accuracy");
        drop(locked);
        // RF GPS_NAV (11 values): h_acc becomes the accuracy; no-fix samples
        // are ignored; a 2D fix has no altitude and so cannot lock.
        clear_rocket_fix_for_test();
        row.data_type = "GPS_NAV".into();
        let v2 = |fix_type: u8| {
            crate::gps_fix::nav_values(
                43.5,
                -78.0,
                150.0,
                Some([1.0, 0.0, 0.0]),
                Some(2.5),
                Some(4.0),
                Some(0.3),
                fix_type,
                12,
            )
            .iter()
            .map(|v| Some(*v))
            .collect::<Vec<_>>()
        };
        row.values = v2(0);
        observe_at(&row, Some(now - 500), Some(now));
        assert!(cache().lock().unwrap().rocket[0].is_none());
        row.values = v2(2);
        observe_at(&row, Some(now - 500), Some(now));
        let value = cache().lock().unwrap().rocket[0]
            .as_ref()
            .unwrap()
            .snapshot();
        assert_eq!(value.altitude_m, None);
        assert_eq!(value.accuracy_m, Some(2.5));
        assert!(!rocket_launch_fix_locked());
        row.values = v2(3);
        observe_at(&row, Some(now - 400), Some(now));
        let value = cache().lock().unwrap().rocket[0]
            .as_ref()
            .unwrap()
            .snapshot();
        assert_eq!(value.altitude_m, Some(150.0));
        assert!(rocket_launch_fix_locked());
        // An FC GPS_NAV is not a rocket fix source.
        clear_rocket_fix_for_test();
        row.sender_id = "FC".into();
        observe_at(&row, Some(now), Some(now));
        assert!(cache().lock().unwrap().rocket[1].is_none());
        row.data_type = "GPS_DATA".into();
        row.values = vec![Some(43.0), Some(-78.0), Some(150.0)];
        clear_rocket_fix_for_test();
        observe_at(&row, Some(now), Some(now));
        assert!(cache().lock().unwrap().rocket[0].is_none());
    }
    #[test]
    fn rf_zero_satellites_revokes_lock_and_source_order_controls_recovery() {
        const CHILD: &str = "GS_ANTENNA_NO_FIX_TEST_CHILD";
        const NAME: &str =
            "antenna::tests::rf_zero_satellites_revokes_lock_and_source_order_controls_recovery";
        if std::env::var_os(CHILD).is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", NAME, "--nocapture", "--test-threads=1"])
                .env(CHILD, "1")
                .env_remove("GS_SIM_CLOCK_FILE")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        let now = 1_767_225_600_000;
        let row = TelemetryRow {
            timestamp_ms: now as i64,
            data_type: "GPS_DATA".into(),
            sender_id: "RF".into(),
            values: vec![Some(43.0), Some(-78.0), Some(150.0)],
            over_range: 0,
            over_range_low: 0,
        };
        let locked = || cache().lock().unwrap().rocket[0].is_some();
        clear_rocket_fix_for_test();
        observe_satellites_at("RF", 12, now, Some(now));
        assert!(
            !locked(),
            "satellite count alone cannot prove a position lock"
        );
        observe_at(&row, Some(now), Some(now));
        assert!(locked());
        observe_satellites_at("FC", 0, now + 1, Some(now));
        assert!(locked(), "other boards cannot revoke RF lock");
        observe_satellites_at("RF", 0, now - 1, Some(now));
        assert!(locked(), "delayed no-fix cannot revoke newer RF GPS");
        observe_satellites_at("RF", 0, now - 15_001, Some(now));
        assert!(locked(), "stale zero must not replace current state");
        observe_satellites_at("RF", 0, now + 1, Some(now));
        assert!(
            !locked(),
            "current RF zero revokes the cached fix immediately"
        );
        for source in [now - 1, now, now + 1] {
            observe_at(&row, Some(source), Some(now));
            assert!(!locked(), "old/equal GPS publication cannot revive no-fix");
        }
        observe(&row);
        assert!(
            !locked(),
            "receipt-only cache cannot bypass publication watermark"
        );
        observe_at(&row, Some(now + 2), Some(now));
        assert!(locked(), "newer valid RF GPS recovers normally");
        observe_satellites_at("RF", 0, now + 1, Some(now));
        assert!(locked());

        clear_rocket_fix_for_test();
        observe_at(&row, Some(200), Some(now));
        observe_satellites_at("RF", 0, 210, Some(now));
        observe_at(&row, Some(209), Some(now));
        assert!(!locked());
        observe_at(&row, Some(211), Some(now));
        assert!(
            !locked(),
            "post-loss boot-relative data has no proven boot session"
        );
        observe_at(&row, Some(now + 1), Some(now));
        assert!(locked(), "a comparable UTC bridge permits valid recovery");

        // A network clock step back: a fix published in the newer epoch is
        // newer than the cached one despite its lower timestamp; a late
        // no-fix from before the step cannot revoke it.
        clear_rocket_fix_for_test();
        observe_at_epoch(&row, Some(now), 3, Some(now));
        assert!(locked());
        let after = now - 4 * 3_600_000;
        observe_at_epoch(&row, Some(after), 4, Some(after));
        assert!(locked(), "post-step fix accepted");
        observe_satellites_at_epoch("RF", 0, now - 1, 3, Some(now));
        assert!(
            locked(),
            "a pre-step no-fix is older than the post-step fix"
        );
        observe_satellites_at_epoch("RF", 0, after + 1, 4, Some(after + 1));
        assert!(!locked(), "a post-step no-fix revokes it");
        observe_at_epoch(&row, Some(now), 3, Some(now + 1));
        assert!(!locked(), "a pre-step fix cannot revive it");

        clear_rocket_fix_for_test();
        observe_at(&row, Some(9_990), Some(now));
        assert!(
            locked(),
            "initial receipt behavior remains available before explicit no-fix"
        );
        observe_satellites_at("RF", 0, 10_000, Some(now));
        observe_satellites_at("RF", 0, 10, Some(now)); // A possible RF reboot.
        for source in [11, 9_990, 10_001] {
            observe_at(&row, Some(source), Some(now));
            assert!(
                !locked(),
                "neither a new boot nor delayed large preboot values prove recovery"
            );
        }
        observe_at(&row, Some(now - 1), Some(now));
        assert!(!locked());
        observe_at(&row, Some(now + 1), Some(now));
        assert!(locked(), "fresh UTC recovers after the reboot ambiguity");

        clear_rocket_fix_for_test();
        observe_satellites_at("RF", 0, 210, Some(now));
        observe_at(&row, Some(now - 1), Some(now));
        assert!(
            !locked(),
            "cross-domain old UTC cannot bypass the synchronized loss bound"
        );
        observe_at(&row, Some(now + 1), Some(now));
        assert!(
            locked(),
            "fresh UTC acquisition can follow boot-relative no-fix"
        );
        for unset_utc in [None, Some(0)] {
            clear_rocket_fix_for_test();
            observe_satellites_at("RF", 0, 210, unset_utc);
            observe_at(&row, Some(now - 1), None);
            assert!(
                !locked(),
                "unorderable domain transition is not proof of recovery"
            );
            observe_at(&row, Some(now - 1), Some(now));
            assert!(
                !locked(),
                "old UTC cannot cross the newly established UTC fence"
            );
            observe_at(&row, Some(now + 1), Some(now + 2));
            assert!(
                locked(),
                "a fixed UTC fence permits later valid recovery without another zero report"
            );
        }
    }

    #[test]
    fn mesh_position_roundtrip_rejects_bad_version_coordinates_age_and_datum() {
        let fix = gpsd_fix(br#"{"class":"TPV","mode":3,"lat":43,"lon":-78,"altMSL":150}"#).unwrap();
        let encoded = encode_position(&fix).unwrap();
        let decoded = decode_position(&encoded).unwrap();
        assert_eq!(decoded.latitude, 43.0);
        assert_eq!(decoded.altitude_reference, AltitudeReference::MeanSeaLevel);
        assert!(!decoded.manual);
        let mut bad = encoded;
        bad[0] = 3;
        assert!(decode_position(&bad).is_none());
        bad = encoded;
        bad[25] = 3;
        assert!(decode_position(&bad).is_none());
        bad = encoded;
        bad[1..9].copy_from_slice(&f64::NAN.to_le_bytes());
        assert!(decode_position(&bad).is_none());
        bad = encoded;
        bad[34..38].copy_from_slice(&15_001u32.to_le_bytes());
        assert!(decode_position(&bad).is_none());
        // A peer without a fix sending zeros is no position.
        bad = encoded;
        bad[1..9].copy_from_slice(&0f64.to_le_bytes());
        bad[9..17].copy_from_slice(&0f64.to_le_bytes());
        assert!(decode_position(&bad).is_none());
    }

    /// (0, 0), NaN and infinite rocket, station and GPSD positions are no fix:
    /// never cached, so never served in the snapshot (map, watch, aiming).
    #[test]
    fn zero_zero_and_non_finite_positions_are_no_fix() {
        assert!(gpsd_fix(br#"{"class":"TPV","mode":3,"lat":0,"lon":0,"altMSL":0}"#).is_none());
        let mut fix =
            gpsd_fix(br#"{"class":"TPV","mode":3,"lat":43,"lon":-78,"altMSL":150}"#).unwrap();
        assert!(fix.valid());
        for (lat, lon) in [(0.0, 0.0), (f64::NAN, -78.0), (43.0, f64::INFINITY)] {
            fix.latitude = lat;
            fix.longitude = lon;
            assert!(!fix.valid(), "{lat}, {lon}");
        }
        // A no-fix rocket row (zeros) never reaches the rocket cache: the
        // same check gates observe_at_epoch.
        let zeros = crate::gps_fix::GpsFix::from_values(&[Some(0.0), Some(0.0), Some(0.0)]);
        assert_eq!(zeros.position(), None);
    }

    /// A station with no GPS still shows on the other station's map: its saved
    /// position travels as version 2 and arrives marked saved, not live.
    #[test]
    fn a_saved_position_travels_marked_saved() {
        let mut fix =
            gpsd_fix(br#"{"class":"TPV","mode":3,"lat":43,"lon":-78,"altMSL":150}"#).unwrap();
        fix.manual = true;
        fix.age_ms = u64::MAX;
        let encoded = encode_position(&fix).expect("a saved position has no age limit");
        assert_eq!(encoded[0], 2);
        let decoded = decode_position(&encoded).unwrap();
        assert!(decoded.manual);
        assert_eq!(decoded.age_ms, 0);
        assert_eq!(decoded.longitude, -78.0);
    }
}
