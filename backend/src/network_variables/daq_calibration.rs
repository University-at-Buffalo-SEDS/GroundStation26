//! Filter, thermal, calibration and DAQ log-clock packets, persisted toggles and qualification checks.

use super::*;

pub(super) fn filter_packet(cfg: &crate::loadcell::LoadcellCalibrationFile) -> Result<Packet> {
    crate::loadcell::validate_thermal(cfg).map_err(anyhow::Error::msg)?;
    let payload: Vec<u8> = ["KG1000", "KG50"]
        .iter()
        .flat_map(|sensor| {
            cfg.noise
                .get(*sensor)
                .map(|n| n.tau_ms)
                .unwrap_or(0.)
                .to_le_bytes()
        })
        .collect();
    packet_bytes("DAQ_FILTER_CALIBRATION", "SD_CARD", Arc::from(payload))
}
pub(super) fn thermal_packet(cfg: &crate::loadcell::LoadcellCalibrationFile) -> Result<Packet> {
    crate::loadcell::validate_thermal(cfg).map_err(anyhow::Error::msg)?;
    let mut payload = Vec::with_capacity(16);
    for sensor in ["KG1000", "KG50"] {
        let t = cfg.thermal.get(sensor).cloned().unwrap_or_default();
        payload.extend_from_slice(&t.reference_c.to_le_bytes());
        payload.extend_from_slice(&t.raw_per_c.to_le_bytes());
    }
    packet_bytes("DAQ_THERMAL_CALIBRATION", "SD_CARD", Arc::from(payload))
}
pub(super) fn calibration_packet(cfg: &crate::loadcell::LoadcellCalibrationFile) -> Result<Packet> {
    let values = [
        cfg.ch1.m.unwrap_or(1.0),
        cfg.ch1.b.unwrap_or(0.0)
            - cfg
                .ch1_zero_raw
                .map(|z| cfg.ch1.m.unwrap_or(1.0) * z + cfg.ch1.b.unwrap_or(0.0))
                .unwrap_or(0.0),
        cfg.iadc.m.unwrap_or(1.0),
        cfg.iadc.b.unwrap_or(0.0),
    ];
    anyhow::ensure!(
        values.iter().all(|value| value.is_finite()),
        "DAQ calibration contains a non-finite coefficient"
    );
    let mut payload = Vec::with_capacity(16);
    for value in values {
        payload.extend_from_slice(&value.to_le_bytes());
    }
    packet_bytes(DAQ_CALIBRATION_TYPE, "SD_CARD", Arc::from(payload))
}
pub(super) fn kg50_calibration_packet(
    cfg: &crate::loadcell::LoadcellCalibrationFile,
) -> Result<Packet> {
    let values = crate::loadcell::kg50_daq_coefficients(cfg).map_err(anyhow::Error::msg)?;
    let payload: Vec<u8> = values.iter().flat_map(|v| v.to_le_bytes()).collect();
    packet_bytes(DAQ_KG50_CALIBRATION_TYPE, "SD_CARD", Arc::from(payload))
}
/// The station's MCP3564R reference for the DAQ (`loadcell::mcp_reference`),
/// 4 bytes f32 LE. The DAQ refuses one outside 1.9-2.6 V.
pub(super) fn mcp_reference_packet(
    cfg: &crate::loadcell::LoadcellCalibrationFile,
) -> Result<Packet> {
    crate::loadcell::mcp_reference::validate(cfg.mcp_vref_v).map_err(anyhow::Error::msg)?;
    packet_bytes(
        DAQ_MCP_REFERENCE_TYPE,
        "SD_CARD",
        Arc::from(cfg.mcp_vref_v.to_le_bytes()),
    )
}
/// The DAQ's flattened calibration floats in identity order: loadcell (4),
/// KG50 (7), thermal (4), filter (2).
pub(super) fn daq_calibration_floats(
    cfg: &crate::loadcell::LoadcellCalibrationFile,
) -> Result<Vec<f32>> {
    let amp2 = crate::loadcell::daq_board_calibration(cfg);
    let mut floats = Vec::with_capacity(17);
    for packet in [
        calibration_packet(&amp2)?,
        kg50_calibration_packet(&amp2)?,
        thermal_packet(&amp2)?,
        filter_packet(&amp2)?,
    ] {
        floats.extend(
            packet
                .payload()
                .chunks_exact(4)
                .map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]])),
        );
    }
    anyhow::ensure!(
        floats.len() == 17,
        "DAQ calibration payloads are not 17 floats"
    );
    Ok(floats)
}
/// CRC-32 of the calibration floats then the applied reference, all LE.
pub(super) fn daq_identity_of(floats: &[f32], vref: f32) -> u32 {
    let mut hasher = crc32fast::Hasher::new();
    for value in floats {
        hasher.update(&value.to_le_bytes());
    }
    hasher.update(&vref.to_le_bytes());
    hasher.finalize()
}
/// The config identity the DAQ reports for the calibration this station
/// publishes from `cfg` (DAQ-Board `daq_calibration_identity`): CRC-32 of the
/// four payloads in the order loadcell, KG50, thermal, filter, continued over
/// the MCP3564R reference float the station sends (DAQ_MCP_REFERENCE).
/// Opaque: it hashes the bytes on the wire, whatever their units.
pub fn daq_calibration_identity(cfg: &crate::loadcell::LoadcellCalibrationFile) -> Result<u32> {
    Ok(daq_identity_of(
        &daq_calibration_floats(cfg)?,
        cfg.mcp_vref_v,
    ))
}
/// The identity the DAQ reports when it took this station's calibration while
/// still on reference `old_vref` and then converted it to the station's
/// reference (DAQ-Board `apply_mcp_reference` / `daq_calibration_scale_input`,
/// replicated in its float order). That happens when its requests are answered
/// calibration first after a reference change; it is the station's own value,
/// stale, and re-sending the calibration fixes it.
pub fn daq_identity_after_board_rescale(
    cfg: &crate::loadcell::LoadcellCalibrationFile,
    old_vref: f32,
) -> Result<u32> {
    let mut c = daq_calibration_floats(cfg)?;
    let vref = cfg.mcp_vref_v;
    let k = vref as f64 / old_vref as f64;
    c[0] = (c[0] as f64 / k) as f32;
    let mut scale = 1.0_f64;
    for i in 1..=4 {
        scale *= k;
        c[4 + i] = (c[4 + i] as f64 / scale) as f32;
    }
    c[4 + 5] = (c[4 + 5] as f64 * k) as f32;
    c[11 + 1] = (c[11 + 1] as f64 * k) as f32;
    c[11 + 3] = (c[11 + 3] as f64 * k) as f32;
    Ok(daq_identity_of(&c, vref))
}
/// The identity of the DAQ's built-in calibration (a wiped store with nothing
/// from the station yet): unit slopes, zero offsets, identity KG50 polynomial,
/// no thermal compensation, no filtering, at the nominal reference.
pub fn daq_default_identity() -> u32 {
    let values: [f32; 17] = [
        1.0, 0.0, 1.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0,
    ];
    daq_identity_of(&values, crate::loadcell::mcp_reference::NOMINAL_MCP_VREF_V)
}
pub fn set_daq_calibration(
    router: &Router,
    cfg: &crate::loadcell::LoadcellCalibrationFile,
) -> Result<()> {
    if let Ok(identity) = daq_calibration_identity(cfg) {
        crate::board_config_sync::note_daq_published(router, identity);
    }
    let request = crate::qualification_requests::Request::begin("set_daq_calibration");
    // The reference goes first and stands alone: the DAQ converts its own
    // calibration copy when the reference changes, so it must not take the
    // station's (already converted) calibration under the old reference.
    crate::board_config_sync::note_daq_reference(cfg.mcp_vref_v);
    let reference = mcp_reference_packet(cfg).and_then(|packet| request.submit(router, packet));
    // The input stands alone: unusable AMP2 coefficients must not hold back a
    // physical input selection, so it is sent even when they fail.
    let calibration = (|| -> Result<()> {
        let amp2 = crate::loadcell::daq_board_calibration(cfg);
        let thermal = thermal_packet(&amp2)?;
        let filter = filter_packet(&amp2)?;
        let kg50 = kg50_calibration_packet(&amp2)?;
        request.submit(router, calibration_packet(&amp2)?)?;
        request.submit(router, kg50)?;
        request.submit(router, thermal)?;
        request.submit(router, filter)
    })();
    let input = request.submit(router, kg50_input_packet(cfg)?);
    let kg1000_input = request.submit(router, kg1000_input_packet(cfg)?);
    reference.and(calibration).and(input).and(kg1000_input)
}
/// DAQ_KG1000_INPUT, stamped with the selection's revision like DAQ_KG50_INPUT.
pub(super) fn kg1000_input_packet(
    cfg: &crate::loadcell::LoadcellCalibrationFile,
) -> Result<Packet> {
    packet_bytes_at(
        "DAQ_KG1000_INPUT",
        "SD_CARD",
        Arc::from([cfg.kg1000_input.wire()]),
        match cfg.kg1000_input_stamp_ms {
            0 => get_current_timestamp_ms(),
            stamp => stamp,
        },
    )
}
pub fn set_daq_kg1000_input(
    router: &Router,
    cfg: &crate::loadcell::LoadcellCalibrationFile,
) -> Result<()> {
    crate::qualification_requests::Request::begin("set_daq_kg1000_input")
        .submit(router, kg1000_input_packet(cfg)?)
}
/// Stamped with the selection's revision rather than the time of sending. The
/// SDK drops a value older than the one a board has cached from this sender, so
/// a station clock stepped backwards would otherwise leave the DAQ stuck on the
/// old input. Re-sending the same revision is accepted; only the nonce differs.
pub(super) fn kg50_input_packet(cfg: &crate::loadcell::LoadcellCalibrationFile) -> Result<Packet> {
    packet_bytes_at(
        "DAQ_KG50_INPUT",
        "SD_CARD",
        Arc::from([cfg.kg50_input.wire()]),
        match cfg.kg50_input_stamp_ms {
            0 => get_current_timestamp_ms(),
            stamp => stamp,
        },
    )
}
pub fn set_daq_kg50_input(
    router: &Router,
    cfg: &crate::loadcell::LoadcellCalibrationFile,
) -> Result<()> {
    crate::qualification_requests::Request::begin("set_daq_kg50_input")
        .submit(router, kg50_input_packet(cfg)?)
}
pub(super) fn daq_log_clock_payload(
    session: u64,
    clock: &crate::telemetry_db::LaunchClockMsg,
    launch_now: i64,
    network_now: i64,
) -> Result<Vec<u8>> {
    use crate::telemetry_db::LaunchClockKind;
    let deadline = if clock.kind == LaunchClockKind::Idle {
        0
    } else {
        let anchor = clock
            .anchor_timestamp_ms
            .context("Launch clock has no anchor")?;
        let countdown = if clock.kind == LaunchClockKind::TMinus {
            clock.duration_ms.unwrap_or(0)
        } else {
            0
        };
        let deadline = network_now
            .saturating_add(anchor.saturating_sub(launch_now))
            .saturating_add(countdown)
            .saturating_add(20_000);
        anyhow::ensure!(
            (315_532_800_000..4_354_819_200_000).contains(&deadline),
            "Set GroundStation/network UTC before timestamped DAQ launch logging"
        );
        deadline as u64
    };
    let session = if deadline == 0 { 0 } else { session };
    anyhow::ensure!(
        deadline == 0 || session != 0,
        "DAQ launch session must be nonzero"
    );
    Ok([session.to_le_bytes(), deadline.to_le_bytes()].concat())
}
pub(super) fn daq_log_clock_packet(pair: [u64; 2], stamp: u64) -> Result<Packet> {
    Ok(Packet::new(
        crate::telemetry_schema::data_type("DAQ_LOG_CLOCK"),
        &[crate::telemetry_schema::endpoint("SD_CARD")],
        Board::GroundStation.sender_id(),
        stamp,
        Arc::<[u8]>::from([pair[0].to_le_bytes(), pair[1].to_le_bytes()].concat()),
    )?
    .with_nonce(NETWORK_VARIABLE_NONCE.fetch_add(1, Ordering::Relaxed)))
}
/* A control revision, independent of UTC corrections. Commit it atomically
 * with the unchanged16-byte value; replays must never create a new revision. */
pub(super) fn commit_daq_clock_pair(
    guard: &mut VariableStore,
    pair: [u64; 2],
    wall_ms: u64,
) -> Result<u64> {
    let mut next = guard.values;
    if next.daq_log_clock != pair || next.daq_log_clock_stamp == 0 {
        next.daq_log_clock_stamp = next
            .daq_log_clock_stamp
            .checked_add(1)
            .context("DAQ launch-clock revision exhausted")?
            .max(wall_ms);
    }
    next.daq_log_clock = pair;
    next.daq_log_last_session = next.daq_log_last_session.max(pair[0]);
    guard.commit(next)?;
    Ok(next.daq_log_clock_stamp)
}
pub(super) fn cached_daq_log_clock_packet() -> Result<Packet> {
    let values = store()
        .lock()
        .expect("network-variable store lock poisoned")
        .values;
    daq_log_clock_packet(values.daq_log_clock, values.daq_log_clock_stamp)
}
/// Exact retained payload/revision for the launch-clock journal. No disk I/O.
pub fn persisted_daq_log_clock_with_revision() -> Option<([u64; 2], u64)> {
    let values = store()
        .lock()
        .expect("network-variable store lock poisoned")
        .values;
    (values.daq_log_clock_stamp != 0).then_some((values.daq_log_clock, values.daq_log_clock_stamp))
}
pub(super) fn restore_daq_clock_snapshot(
    guard: &mut VariableStore,
    pair: [u64; 2],
    stamp: u64,
) -> Result<bool> {
    anyhow::ensure!(
        stamp != 0
            && ((pair[0] == 0 && pair[1] == 0)
                || (pair[0] != 0 && (315_532_800_000..4_354_819_200_000).contains(&pair[1]))),
        "Invalid retained DAQ launch-clock snapshot"
    );
    if guard.values.daq_log_clock_stamp != 0 {
        anyhow::ensure!(
            guard.values.daq_log_clock == pair && guard.values.daq_log_clock_stamp == stamp,
            "Existing DAQ launch-clock revision differs from the journal"
        );
        return Ok(false);
    }
    anyhow::ensure!(
        guard.values.daq_log_clock == [0, 0] || guard.values.daq_log_clock == pair,
        "Legacy DAQ launch-clock value differs from the journal"
    );
    let mut next = guard.values;
    next.daq_log_clock = pair;
    next.daq_log_clock_stamp = stamp;
    next.daq_log_last_session = next.daq_log_last_session.max(pair[0]);
    guard.commit(next)?;
    Ok(true)
}
/// Restore only a missing/unstamped matching cache. Preserve the literal stamp;
/// never refresh it from wall time, publish, or roll back a conflicting revision.
pub fn restore_persisted_daq_log_clock_snapshot(pair: [u64; 2], stamp: u64) -> Result<bool> {
    restore_daq_clock_snapshot(
        &mut store()
            .lock()
            .expect("network-variable store lock poisoned"),
        pair,
        stamp,
    )
}
pub fn next_daq_log_session(anchor_ms: i64) -> u64 {
    let values = store()
        .lock()
        .expect("network-variable store lock poisoned")
        .values;
    let last = values.daq_log_last_session.max(values.daq_log_clock[0]);
    (anchor_ms.max(1) as u64).max(last.saturating_add(1))
}
pub(super) fn usable_daq_utc(network_ms: Option<u64>, wall_ms: i64) -> i64 {
    network_ms
        .and_then(|ms| i64::try_from(ms).ok())
        .filter(|ms| (315_532_800_000..4_354_819_200_000).contains(ms))
        .unwrap_or(wall_ms)
}
pub fn set_daq_log_clock(
    router: &Router,
    session: u64,
    clock: &crate::telemetry_db::LaunchClockMsg,
) -> Result<()> {
    let request = crate::qualification_requests::Request::begin("set_daq_log_clock");
    let launch_now = crate::telemetry_task::procedure_clock::timestamp_ms();
    let network_now = usable_daq_utc(
        router.network_time().and_then(|t| t.unix_time_ms),
        launch_now,
    );

    let payload = daq_log_clock_payload(session, clock, launch_now, network_now)?;
    // Body and revision share one durable cache commit. UTC rollback and
    // primary restart cannot make an older launch/T0/reset appear newer.
    let pair = [
        u64::from_le_bytes(payload[..8].try_into().unwrap()),
        u64::from_le_bytes(payload[8..].try_into().unwrap()),
    ];
    let stamp = {
        let mut guard = store()
            .lock()
            .expect("network-variable store lock poisoned");
        let revision = commit_daq_clock_pair(&mut guard, pair, get_current_timestamp_ms())?;
        // Publish ordering follows the durable commit; no SDK lock is taken
        // while holding either application lock.
        PENDING_DAQ_CLOCK.lock().unwrap().record(pair, revision);
        revision
    };
    request.submit(router, daq_log_clock_packet(pair, stamp)?)?;
    PENDING_DAQ_CLOCK.lock().unwrap().accepted((pair, stamp));
    DAQ_CLOCK_RETRY_WARNED.store(false, Ordering::Relaxed);
    Ok(())
}
/// Retry only an unadmitted durable revision. Keep its original deadline/stamp.
/// Once admitted, SDK reliable delivery and managed reconnect replay own it.
/// Returns true only when an outstanding snapshot was admitted this call.
pub(super) fn retry_pending_daq_log_clock(router: &Router) -> Result<bool> {
    if crate::rrls::is_rrls() || router.sender().as_ref() != "GS" {
        return Ok(false);
    }
    let Some((pair, stamp)) = PENDING_DAQ_CLOCK.lock().unwrap().desired else {
        return Ok(false);
    };
    let request = crate::qualification_requests::Request::begin("retry_pending_daq_log_clock");
    match request.submit(router, daq_log_clock_packet(pair, stamp)?) {
        Ok(()) => {
            PENDING_DAQ_CLOCK.lock().unwrap().accepted((pair, stamp));
            DAQ_CLOCK_RETRY_WARNED.store(false, Ordering::Relaxed);
            Ok(true)
        }
        Err(error) => {
            let failures = DAQ_CLOCK_RETRY_FAILURES.fetch_add(1, Ordering::Relaxed) + 1;
            if !DAQ_CLOCK_RETRY_WARNED.swap(true, Ordering::Relaxed) {
                log::warn!(
                    "DAQ launch-clock publication remains pending after SDK admission failure ({failures} retry failures): {error}"
                );
            }
            Err(error)
        }
    }
}
#[cfg(test)]
pub(super) fn toggle_persisted(store: &mut VariableStore) -> Result<bool> {
    let mut next = store.values;
    next.av_bay_underglow = !next.av_bay_underglow;
    store.commit(next)?;
    Ok(store.values.av_bay_underglow)
}
#[cfg(test)]
pub(super) fn set_persisted_flight_state(store: &mut VariableStore, state: u8) -> Result<()> {
    anyhow::ensure!(state <= 15, "invalid flight-state value {state}");
    let mut next = store.values;
    next.flight_state = state;
    store.commit(next)
}
pub fn underglow_enabled() -> bool {
    store()
        .lock()
        .expect("network-variable store lock poisoned")
        .values
        .av_bay_underglow
}
pub fn flight_buzzer_enabled() -> bool {
    store()
        .lock()
        .expect("network-variable store lock poisoned")
        .values
        .flight_buzzer
}
/// The last saved flight state. Never waits for a save in progress: the router
/// worker reads it.
pub fn flight_state() -> u8 {
    store();
    SAVED_FLIGHT_STATE
        .get()
        .expect("set with the store")
        .load(Ordering::Acquire)
}
/// Qualification uses the engine's completed-sample marker to distinguish a
/// fresh isolated boot from a process restart with intentionally retained data.
/// Production startup never calls this check or changes the cached state.
pub(crate) fn verify_normal_qualification_boot() -> Result<()> {
    let marker = std::env::var_os("FIRMWARE_SIM_SAMPLE_FILE")
        .context("normal qualification requires the engine sample marker")?;
    let completed = fs::read_to_string(marker)
        .context("read normal qualification sample marker")?
        .trim()
        .parse::<usize>()
        .context("parse normal qualification sample marker")?;
    verify_qualification_boot_cache(&cache_path(), completed, flight_state())
}
pub(super) fn verify_qualification_boot_cache(
    path: &Path,
    completed: usize,
    actual: u8,
) -> Result<()> {
    let cached = read_persisted(path);
    if completed == 0 {
        anyhow::ensure!(
            cached.is_none(),
            "fresh normal qualification requires an isolated empty cache"
        );
        anyhow::ensure!(
            actual == 0,
            "fresh normal qualification must boot actual Startup0"
        );
    } else {
        let cached =
            cached.context("restarted normal qualification requires valid retained state")?;
        anyhow::ensure!(
            actual == cached.flight_state,
            "restarted normal qualification must restore the exact persisted flight state"
        );
    }
    Ok(())
}
