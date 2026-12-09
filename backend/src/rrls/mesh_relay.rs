//! `Mesh` construction, air shares, relay decisions, the tick and station-state publication.

use super::*;

impl Mesh {
    pub fn new(role: Role, session: u32) -> Self {
        Self {
            role,
            // The rocket side uses header templates (with_small_packet_transport).
            side_frames: std::sync::Mutex::new(sedsnet::side_peek::SideFramePeeker::new(true)),
            settings_framing: None,
            budget: None,
            budget_requested: false,
            budget_profile: None,
            budget_actual: None,
            budget_inflight: false,
            budget_transport_fault: false,
            voice_enabled: false,
            voice_seen: None,
            settings_peer_seen: None,
            pairing_peer_seen: None,
            settings_inbox: VecDeque::new(),
            command_proxy_inbox: VecDeque::new(),
            started: Instant::now(),
            clock_origin_ms: crate::simulation_clock_ms().unwrap_or(0),
            #[cfg(test)]
            budget_test_clock: None,
            #[cfg(test)]
            abort_owed_for_test: false,
            session,
            sequence: 0,
            last_health_sent: None,
            health_repeat: None,
            last_position_sent: None,
            station_state: Default::default(),
            station_state_seen: None,
            primary_session: None,
            primary_sequence: 0,
            health_received: None,
            health_streak_since: None,
            takeover: false,
            abort_egress_until: None,
            first_tick: None,
            primary_direct: true,
            primary_av_bay_routed: false,
            handback_waiting_since: None,
            av_bay_routed: false,
            handback_grace_until: None,
            last_direct: None,
            direct_since: None,
            fallback: false,
            relay_changed_at: None,
            relay_reason: None,
            relay_transitions: 0,
            av_bay_heard: None,
            relay_suppressed_no_av_bay: 0,
            relay_seen: None,
            topology_peer_seen: None,
            topology_relay_rx: None,
            last_ready_sequence: None,
            owed_turn_was_budget: false,
            last_ready_sent: None,
            queue: VecDeque::new(),
            bytes: 0,
            dropped: 0,
            forwarded: 0,
            relayed_frames: 0,
            relay_envelope_bytes: 0,
            templates: VecDeque::new(),
            active_transmission: None,
            active_frame_count: 0,
            active_recovery_control: false,
            active_cancelled: false,
            active_survives_clear: false,
            next_transmission: 0,
            discovery_balance_bytes: 0,
            receipt_service_pending: false,
            active_fair_delta_bytes: 0,
            fair_overhead_bytes: std::env::var("GS_RADIO_AIR_FRAME_OVERHEAD_BYTES")
                .ok()
                .and_then(|value| value.parse::<u16>().ok())
                .filter(|value| *value <= 256)
                .unwrap_or(16),
        }
    }
    pub fn now(&self) -> u64 {
        #[cfg(test)]
        if let Some(now) = self.budget_test_clock {
            return now;
        }
        // A linked emulator can run far slower than wall time. Liveness, relay
        // leases and UART drain must advance on the same explicit test clock.
        // Ordinary stations and standalone HITL retain their monotonic clock.
        crate::simulation_clock_ms()
            .unwrap_or_else(|| self.started.elapsed().as_millis().min(u64::MAX as u128) as u64)
    }
    pub(super) fn direct(&mut self, now: u64) {
        // A gap longer than DIRECT_GAP_MS restarts restoration. One-Hz reports
        // keep it running; sparse bursts every few seconds never complete it.
        if self
            .last_direct
            .is_none_or(|v| now.saturating_sub(v) >= DIRECT_GAP_MS)
        {
            self.direct_since = Some(now);
        }
        self.last_direct = Some(now);
    }
    /// Whether air this station's modem hears is charged against its own
    /// pacing. An RRLS that is relaying hears mostly the AV-bay downlink it is
    /// about to forward, already paid for by the RF board's own share; charging
    /// it again starved the relay (rrls_relay_share_carries_the_downlink_it_hears).
    /// The primary and an RRLS in standby keep charging heard air.
    pub(crate) fn charges_heard_air(&self, now: u64) -> bool {
        !(self.role == Role::Rrls && self.active(now))
    }
    pub fn active(&self, now: u64) -> bool {
        match self.role {
            Role::Primary => {
                self.fallback
                    && self
                        .relay_seen
                        .is_some_and(|v| now.saturating_sub(v) < LEASE_MS)
            }
            Role::Rrls => {
                !self.primary_direct
                    && self
                        .health_received
                        .is_some_and(|v| now.saturating_sub(v) < RRLS_RELAY_LEASE_MS)
            }
        }
    }
    pub(crate) fn recovery_air_share(&self, now: u64) -> Option<u8> {
        // The AV-bay link comes first: the primary always keeps its profile
        // share. It used to drop to 15% as soon as it requested a relay (no
        // direct AV-bay frame for 3 s), RRLS present or not, and to hold that
        // until 5 s of continuous direct frames. On the bench (no RRLS) that
        // left the uplink about 390 B/s: one ACK-sized frame per burst cycle,
        // under the AV bay's ACK demand, so the router queue grew without
        // bound and commands, heartbeats and time sync got no airtime.
        if self.role == Role::Primary {
            return None;
        }
        self.negotiated_air_share(now)
    }
    /// The share the relay budget protocol negotiated (or would request) for
    /// this station. Applied as airtime only for an RRLS; for the primary it
    /// is protocol state and diagnostics.
    pub(crate) fn negotiated_air_share(&self, now: u64) -> Option<u8> {
        if self.budget_requested {
            return Some(
                self.budget
                    .as_ref()
                    .map_or(if self.role == Role::Primary { 15 } else { 35 }, |budget| {
                        budget.peek_share(now)
                    }),
            );
        }
        match self.role {
            // Match the advertised relay request even before READY is received.
            Role::Primary if self.fallback => Some(15),
            Role::Rrls if self.active(now) => Some(35),
            _ => None,
        }
    }
    /// Primary relay decision with hysteresis. Enter relay only after
    /// LOSS_MS with no direct AV-bay frame (and not within DIRECT_MIN_DWELL_MS
    /// of a restore); leave only after RESTORE_MS of continuous direct frames
    /// and at least RELAY_MIN_DWELL_MS in relay.
    pub(super) fn decide_relay(&mut self, now: u64) {
        // Before any direct frame, after a slow first tick the gap runs from
        // that tick: the station's radio only listens once its startup modem
        // check has finished (about 8 s), so counting from the mesh's creation asked
        // for the relay at boot while the AV bay was audible, and the 10 s
        // relay dwell then held both stations in relay mode to 18 s.
        let first_tick = *self.first_tick.get_or_insert(now);
        let listening_since = if first_tick.saturating_sub(self.clock_origin_ms) > LOSS_MS {
            first_tick
        } else {
            self.clock_origin_ms
        };
        let gap = self
            .last_direct
            .map_or(now.saturating_sub(listening_since), |v| {
                now.saturating_sub(v)
            });
        let dwell = self.relay_changed_at.map(|at| now.saturating_sub(at));
        if !self.fallback {
            // The first request after startup has no prior restore to respect.
            let settled = dwell.is_none_or(|d| d >= DIRECT_MIN_DWELL_MS);
            if gap >= LOSS_MS && settled {
                self.set_relay(true, now, RelayReason::DirectLost { gap_ms: gap });
            }
        } else {
            // An operator Abort not yet confirmed by the AV bay takes the
            // direct path back at the first direct AV-bay frame: in relay the
            // station sends nothing direct, and with no RRLS on the air (or
            // one that does not hear the AV bay) the Abort's copies and the
            // readback stopped for the whole RESTORE_MS after a 4 s cut
            // (the AV bay confirmed 12 s after the press).
            if self.role == Role::Primary
                && gap < DIRECT_GAP_MS
                && self.last_direct.is_some()
                && self.abort_owed()
            {
                self.set_relay(false, now, RelayReason::AbortDirectHeard);
                return;
            }
            let continuous = self
                .direct_since
                .filter(|_| gap < DIRECT_GAP_MS)
                .map(|since| now.saturating_sub(since));
            let settled = dwell.is_none_or(|d| d >= RELAY_MIN_DWELL_MS);
            if let Some(continuous) = continuous
                && continuous >= RESTORE_MS
                && settled
            {
                self.set_relay(
                    false,
                    now,
                    RelayReason::DirectRestored {
                        continuous_ms: continuous,
                    },
                );
            }
        }
    }
    /// An operator Abort is owed to the AV bay (`comms::abort_owed`).
    fn abort_owed(&self) -> bool {
        #[cfg(test)]
        return self.abort_owed_for_test;
        #[cfg(not(test))]
        crate::comms::abort_owed()
    }
    pub(super) fn set_relay(&mut self, fallback: bool, now: u64, reason: RelayReason) {
        if self.role == Role::Primary {
            PRIMARY_RELAYING.store(fallback, std::sync::atomic::Ordering::Release);
        }
        if self.fallback != fallback {
            self.relay_transitions = self.relay_transitions.saturating_add(1);
            log::info!(
                "Radio recovery: {} ({})",
                if fallback {
                    "requesting RRLS relay"
                } else {
                    "direct AV-bay path restored"
                },
                reason.describe()
            );
        }
        self.fallback = fallback;
        self.relay_changed_at = Some(now);
        self.relay_reason = Some(reason);
    }
    /// Radio test escape (radio_reject_test): an Abort was not confirmed
    /// through the relay, so the primary takes its direct path now instead of
    /// waiting out RESTORE_MS. It may ask for the relay again only after
    /// DIRECT_MIN_DWELL_MS, which covers the Abort's remaining retries.
    pub(crate) fn force_direct(&mut self, now: u64) {
        if self.role == Role::Primary && self.fallback {
            self.set_relay(false, now, RelayReason::RadioTestAbortEscape);
        }
    }
    /// Test fixtures that model an RRLS which hears the AV bay throughout
    /// (the relay case) without feeding it direct AV-bay frames.
    #[cfg(test)]
    pub(crate) fn assume_av_bay_heard_for_test(&mut self) {
        // hears_av_bay() saturates now - heard to 0: always fresh.
        self.av_bay_heard = Some(u64::MAX);
    }
    /// Test fixtures for a primary whose radio has listened since the mesh was
    /// created, so a first tick LOSS_MS or more later finds the AV bay silent
    /// for that long and requests the relay at once.
    #[cfg(test)]
    pub(crate) fn assume_listening_since_boot_for_test(&mut self) {
        self.first_tick = Some(self.clock_origin_ms);
    }
    /// RRLS: it heard the AV bay recently enough for relaying to help.
    pub(super) fn hears_av_bay(&self, now: u64) -> bool {
        self.av_bay_heard
            .is_some_and(|heard| now.saturating_sub(heard) < RRLS_AV_BAY_FRESH_MS)
    }
    pub(crate) fn relay_decision(&self, now: u64) -> RelayDecision {
        RelayDecision {
            relay_requested: self.fallback,
            changed_ago_ms: self.relay_changed_at.map(|at| now.saturating_sub(at)),
            reason: self.relay_reason.map(|reason| reason.describe()),
            transitions: self.relay_transitions,
            direct_age_ms: self.last_direct.map(|last| now.saturating_sub(last)),
            direct_continuous_ms: self
                .direct_since
                .filter(|_| {
                    self.last_direct
                        .is_some_and(|l| now.saturating_sub(l) < DIRECT_GAP_MS)
                })
                .map(|since| now.saturating_sub(since)),
            rrls_hears_av_bay: (self.role == Role::Rrls).then(|| self.hears_av_bay(now)),
            rrls_suppressed_no_av_bay: self.relay_suppressed_no_av_bay,
        }
    }
    pub fn tick(&mut self, now: u64) {
        self.observe_settings_framing(now);
        self.update_takeover(now);
        if self.role == Role::Primary {
            self.decide_relay(now);
            if self
                .last_health_sent
                .is_none_or(|v| now.saturating_sub(v) >= 500)
            {
                let mut payload = self.session.to_le_bytes().to_vec();
                payload.extend_from_slice(&self.sequence.to_le_bytes());
                payload.push(
                    if self.fallback { 0 } else { HEALTH_DIRECT }
                        | if self.av_bay_routed {
                            HEALTH_AV_BAY_ROUTED
                        } else {
                            0
                        },
                );
                if let Some(budget) = self.budget.as_mut() {
                    budget.health(self.session, self.sequence, !self.fallback, now);
                }
                self.sequence = self.sequence.wrapping_add(1);
                self.last_health_sent = Some(now);
                self.health_repeat = self.fallback.then(|| payload.clone());
                self.enqueue(
                    Outgoing {
                        command: true,
                        bytes: encode(HEALTH, &payload),
                    },
                    255,
                    now,
                );
            } else if self.fallback
                && self
                    .last_health_sent
                    .is_some_and(|v| now.saturating_sub(v) >= HEALTH_REPEAT_MS)
                && let Some(payload) = self.health_repeat.take()
            {
                self.enqueue(
                    Outgoing {
                        command: true,
                        bytes: encode(HEALTH, &payload),
                    },
                    255,
                    now,
                );
            }
        } else {
            // A lapsed lease stops admission (incoming checks active); frames
            // already queued keep their own deadlines. Direct HEALTH, which
            // ends the relay outright, still clears them (incoming HEALTH).
            if !self.active(now) && !self.voice_enabled {
                self.last_ready_sent = None;
            }
            let peer_fresh = self
                .health_received
                .is_some_and(|last| now.saturating_sub(last) < LEASE_MS);
            // READY moves the primary's uplink onto this relay. Offer it only
            // while this station hears the AV bay; otherwise relaying would
            // just repeat the primary's uplink on the same air.
            if (self.active(now) && self.hears_av_bay(now) || self.voice_enabled && peer_fresh)
                && self
                    .last_ready_sent
                    .is_none_or(|last| now.saturating_sub(last) >= 500)
            {
                let mut ready = self.primary_session.unwrap().to_le_bytes().to_vec();
                ready.extend_from_slice(&self.primary_sequence.to_le_bytes());
                self.enqueue(
                    Outgoing {
                        command: true,
                        bytes: encode(READY, &ready),
                    },
                    255,
                    now,
                );
                self.last_ready_sent = Some(now);
            }
        }
        // Live GPS every 5 s; a saved position (no GPS) only every 30 s.
        if let Some(fix) = crate::antenna::advertised_fix()
            && self.last_position_sent.is_none_or(|last| {
                now.saturating_sub(last) >= if fix.manual { 30_000 } else { 5_000 }
            })
            && let Some(encoded) = crate::antenna::encode_position(&fix)
        {
            let mut payload = Vec::with_capacity(39);
            payload.push(if self.role == Role::Primary { 0 } else { 1 });
            payload.extend_from_slice(&encoded);
            self.enqueue(
                Outgoing {
                    command: true,
                    bytes: encode(POSITION, &payload),
                },
                250,
                now,
            );
            self.last_position_sent = Some(now);
        }
        self.queue_station_state(now);
        self.poll_budget(now);
    }
    /// Primary: the station state to broadcast. A change is queued at once
    /// (then two more copies within 750 ms); unchanged state every
    /// station_state::PERIOD_MS, from tick.
    pub(crate) fn publish_station_state(
        &mut self,
        body: [u8; crate::station_state::BODY_LEN],
        now: u64,
    ) {
        if self.role != Role::Primary {
            return;
        }
        self.station_state.update(body, now);
        self.queue_station_state(now);
    }
    pub(super) fn queue_station_state(&mut self, now: u64) {
        if self.role != Role::Primary {
            return;
        }
        let Some(payload) = self.station_state.due(self.session, now) else {
            return;
        };
        // Only the newest copy waits: it supersedes any queued older one.
        if let Some(i) = self
            .queue
            .iter()
            .position(|q| kind_of(&q.frame.bytes) == Some(STATION_STATE))
        {
            let old = self.queue.remove(i).unwrap();
            self.bytes -= old.frame.bytes.len();
        }
        self.enqueue(
            Outgoing {
                command: true,
                bytes: encode(STATION_STATE, &payload),
            },
            STATION_STATE_PRIORITY,
            now,
        );
    }
}
/// Why the primary last changed its relay request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RelayReason {
    DirectLost { gap_ms: u64 },
    DirectRestored { continuous_ms: u64 },
    RadioTestAbortEscape,
    AbortDirectHeard,
}
impl RelayReason {
    pub(crate) fn describe(self) -> String {
        match self {
            Self::DirectLost { gap_ms } => {
                format!("no direct AV-bay frame for {:.1} s", gap_ms as f64 / 1000.0)
            }
            Self::DirectRestored { continuous_ms } => format!(
                "direct AV-bay frames continuous for {:.1} s",
                continuous_ms as f64 / 1000.0
            ),
            Self::RadioTestAbortEscape => {
                "the radio test was lifted for an Abort the relay did not confirm".into()
            }
            Self::AbortDirectHeard => {
                "a direct AV-bay frame was heard while an Abort is unconfirmed".into()
            }
        }
    }
}
/// Relay decision diagnostics for `/api/rrls/status` and the topology page.
#[derive(Clone, Debug, Serialize, PartialEq)]
pub(crate) struct RelayDecision {
    pub relay_requested: bool,
    pub changed_ago_ms: Option<u64>,
    pub reason: Option<String>,
    pub transitions: u64,
    pub direct_age_ms: Option<u64>,
    pub direct_continuous_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rrls_hears_av_bay: Option<bool>,
    pub rrls_suppressed_no_av_bay: u64,
}
/// Observed physical recovery path, separate from SEDSnet's logical routes.
#[derive(Clone)]
pub(crate) struct TopologyObservation {
    pub peer_age_ms: Option<u64>,
    pub direct_age_ms: Option<u64>,
    pub relaying: bool,
    pub command_ready: bool,
    pub relay_requested: bool,
    /// "since N s: reason" for the last relay request change, if any.
    pub relay_change: Option<String>,
}
impl Mesh {
    pub(super) fn topology_observation(&self, now: u64) -> TopologyObservation {
        TopologyObservation {
            peer_age_ms: self.topology_peer_seen.map(|last| now.saturating_sub(last)),
            direct_age_ms: self.last_direct.map(|last| now.saturating_sub(last)),
            relaying: self.active(now)
                || self
                    .topology_relay_rx
                    .is_some_and(|last| now.saturating_sub(last) < LOSS_MS),
            command_ready: self.active(now),
            relay_requested: self.fallback,
            relay_change: self
                .relay_reason
                .zip(self.relay_changed_at)
                .map(|(reason, at)| {
                    format!(
                        "{} s ago: {}",
                        now.saturating_sub(at) / 1000,
                        reason.describe()
                    )
                }),
        }
    }
}
pub(crate) fn topology_observation() -> Option<TopologyObservation> {
    let (_, shared) = RADIO.get()?;
    let mesh = shared.lock().unwrap();
    (mesh.role == Role::Primary).then(|| mesh.topology_observation(mesh.now()))
}
/// The recovery radio carries, or has been asked to carry, the RRLS relay:
/// either role. A radio statistics read (command mode) must not pause it.
pub(crate) fn relay_engaged() -> bool {
    let Some((_, shared)) = RADIO.get() else {
        return false;
    };
    let mesh = shared.lock().unwrap_or_else(|e| e.into_inner());
    mesh.active(mesh.now()) || mesh.fallback
}
