//! `Mesh` ingress: namespace classification, takeover and incoming frames.

use super::*;

impl Mesh {
    pub(super) fn classify_namespace(&mut self, bytes: &[u8], uplink: bool) -> Option<FrameClass> {
        fn canonical(bytes: &[u8]) -> Option<FrameClass> {
            let p = sedsnet::wire_format::peek_frame_info(bytes).ok()?;
            let gps = p.envelope.ty == crate::telemetry_schema::data_type("GPS_DATA")
                || p.envelope.ty == crate::telemetry_schema::data_type("GPS_NAV");
            // ABORT's schema priority is 0 (class Error), the lowest here: a
            // relayed Abort waited behind relayed telemetry and expired.
            let abort = p.envelope.ty == crate::telemetry_schema::data_type("ABORT");
            Some(FrameClass {
                recovery_control: crate::telemetry_task::is_recovery_control_frame(bytes),
                priority: if gps {
                    255
                } else if abort {
                    254
                // Reliable low-priority telemetry keeps its schema priority and
                // telemetry lifetime; use the UART batch-closing priority floor.
                } else if sedsnet::message_priority(p.envelope.ty) >= 16
                    && (sedsnet::is_reliable_type(p.envelope.ty)
                        || p.reliable.is_some_and(|header| {
                            header.flags & sedsnet::wire_format::RELIABLE_FLAG_UNSEQUENCED == 0
                        }))
                {
                    254
                } else {
                    sedsnet::transport_priority(p.envelope.ty).min(254)
                },
            })
        }
        if sedsnet::wire_bundle::is_bundle(bytes) {
            // A bundle takes its most urgent record's class; it is recovery
            // control when any record is.
            let frames = sedsnet::wire_bundle::unpack_bundle_frames(bytes).ok()?;
            return frames.iter().map(|frame| canonical(frame)).try_fold(
                None,
                |acc: Option<FrameClass>, class| {
                    let class = class?;
                    Some(Some(match acc {
                        None => class,
                        Some(acc) => FrameClass {
                            priority: acc.priority.max(class.priority),
                            recovery_control: acc.recovery_control || class.recovery_control,
                        },
                    }))
                },
            )?;
        }
        if !sedsnet::side_peek::is_side_transport_frame(bytes) {
            return canonical(bytes);
        }
        if bytes.len() < 8 {
            return None;
        }
        let end = bytes.len() - 4;
        if crc(&bytes[..end]) != u32::from_le_bytes(bytes[end..].try_into().ok()?) {
            return None;
        }
        if sedsnet::side_peek::is_side_transport_chunk(bytes) {
            return Some(FrameClass {
                priority: 253,
                recovery_control: true,
            });
        }
        let template = sedsnet::side_peek::side_template_id(bytes)?;
        if let Some((_, frame)) = sedsnet::side_peek::side_full_frame(bytes) {
            let class = canonical(&frame)?;
            if let Some(i) = self
                .templates
                .iter()
                .position(|entry| entry.id == template && entry.uplink == uplink)
            {
                self.templates.remove(i);
            }
            if self.templates.len() >= 256 {
                self.templates.pop_front();
            }
            self.templates.push_back(TemplateClass {
                id: template,
                uplink,
                class,
            });
            return Some(class);
        }
        self.templates
            .iter()
            .find(|entry| entry.id == template && entry.uplink == uplink)
            .map(|entry| entry.class)
    }
    /// RRLS takeover: the primary unheard for TAKEOVER_MS while the AV bay is
    /// heard. Ends after RESTORE_MS of continuous primary HEALTH.
    pub(super) fn update_takeover(&mut self, now: u64) {
        if self.role != Role::Rrls {
            return;
        }
        let since = *self.first_tick.get_or_insert(now);
        let wait = if self.health_received.is_some() {
            TAKEOVER_MS
        } else {
            BOOT_TAKEOVER_MS
        };
        let silent = now.saturating_sub(self.health_received.unwrap_or(since)) >= wait;
        let restored = self
            .health_received
            .is_some_and(|v| now.saturating_sub(v) < LEASE_MS)
            && self
                .health_streak_since
                .is_some_and(|since| now.saturating_sub(since) >= RESTORE_MS);
        if !self.takeover && silent && self.hears_av_bay(now) {
            self.takeover = true;
            log::warn!(
                "RRLS takeover: the primary has been unheard for {wait} ms while the AV bay is heard; this RRLS now commands the AV bay directly"
            );
        } else if self.takeover && restored {
            // Hand back only once the primary can reach the AV bay: after a
            // cut longer than the route lifetime it is heard again before it
            // has rediscovered RF/FC/PB, and an Abort it sent then went nowhere.
            let waiting = *self.handback_waiting_since.get_or_insert(now);
            let waited = now.saturating_sub(waiting);
            if self.primary_av_bay_routed
                || (waited >= HANDBACK_ROUTE_WAIT_MS && !self.av_bay_routed)
            {
                self.takeover = false;
                self.handback_waiting_since = None;
                self.handback_grace_until = Some(now.saturating_add(HANDBACK_GRACE_MS));
                if self.primary_av_bay_routed {
                    log::info!(
                        "RRLS takeover ended: the primary's HEALTH has been continuous for {RESTORE_MS} ms and it has a fresh AV-bay route; authority handed back"
                    );
                } else {
                    log::warn!(
                        "RRLS takeover ended: the primary has been heard for {waited} ms past {RESTORE_MS} ms and reports no AV-bay route, but this RRLS has none either; authority handed back"
                    );
                }
            }
        }
        if !self.takeover || !restored {
            self.handback_waiting_since = None;
        }
        RRLS_HANDBACK_WAITING.store(
            self.handback_waiting(),
            std::sync::atomic::Ordering::Release,
        );
        if self.takeover || self.handback_grace_until.is_some_and(|until| now >= until) {
            self.handback_grace_until = None;
        }
        set_handback_grace_flag(self.handback_grace_until.is_some());
        RRLS_TAKEOVER.store(self.takeover, std::sync::atomic::Ordering::Release);
        if self.abort_egress_until.is_some_and(|until| now >= until) {
            self.abort_egress_until = None;
        }
        set_abort_egress_flag(self.abort_egress_until.is_some());
    }
    /// RRLS operator Abort: ABORT is the one command never refused for lack of
    /// authority. For ABORT_EGRESS_MS a listening RRLS puts its own ABORT frames
    /// (nothing else) on the radio, besides sending the Abort to the primary.
    /// RRLS in takeover: the primary is heard again but reports no AV-bay
    /// route, so this RRLS keeps command (shown to its operator).
    pub(crate) fn handback_grace_open(&self, now: u64) -> bool {
        self.handback_grace_until.is_some_and(|until| now < until)
    }
    pub(crate) fn handback_waiting(&self) -> bool {
        self.takeover && self.handback_waiting_since.is_some() && !self.primary_av_bay_routed
    }
    /// Whether this station's router has a fresh discovery route to
    /// RF/FC/PB. The primary reports it to the RRLS in HEALTH (the hand-back
    /// condition); an RRLS that has one keeps command until the primary does.
    pub fn set_av_bay_routed(&mut self, routed: bool) {
        self.av_bay_routed = routed;
    }
    pub fn open_abort_egress(&mut self, now: u64) {
        if self.role == Role::Rrls {
            self.abort_egress_until = Some(now.saturating_add(ABORT_EGRESS_MS));
            set_abort_egress_flag(true);
        }
    }
    #[cfg(test)]
    pub(crate) fn takeover(&self) -> bool {
        self.takeover
    }
    /// Local router traffic is disabled on RRLS (it observes and relays) except
    /// during a takeover, when it owns the AV bay and transmits directly.
    pub fn local_tx(&self, command: bool, payload: &[u8], now: u64) -> Option<Outgoing> {
        let ty = if self.role == Role::Rrls {
            self.side_frames
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .peek(payload)
                .map(|info| info.ty)
        } else {
            None
        };
        if self.role == Role::Rrls
            && !self.takeover
            && !(self.abort_egress_until.is_some_and(|until| now < until) && is_abort(ty))
            && !(crate::comms::SENDING_RRLS_ABORT_REPEAT.load(std::sync::atomic::Ordering::Acquire)
                && is_abort(ty))
            && !(self.handback_grace_open(now) && is_ack_or_leave(ty))
        {
            return None;
        }
        Some(Outgoing {
            command: true,
            bytes: encode(
                if self.active(now) {
                    if command { UP_COMMAND } else { UP_DATA }
                } else if command {
                    AV_BAY_COMMAND
                } else {
                    AV_BAY_DATA
                },
                payload,
            ),
        })
    }
    /// Returns only locally delivered data/commands. Wrapped traffic is never relayed twice.
    pub fn incoming(&mut self, command: bool, payload: &[u8], now: u64) -> Option<Outgoing> {
        if command && is_envelope(payload) {
            let (kind, data) = decode(payload)?;
            match (self.role, kind) {
                (_, BUDGET_CONTROL | RF_PROFILE_CONTROL) => {
                    if let Some(budget) = self.budget.as_mut() {
                        budget.incoming(payload, now);
                    }
                    self.poll_budget(now);
                    None
                }
                (_, settings_framing::KIND) => {
                    let context = self.settings_context(now);
                    let free = MAX_BYTES
                        .saturating_sub(self.bytes)
                        .saturating_sub(self.settings_reserved_bytes());
                    let result = self.settings_framing.as_mut().map(|state| {
                        state.incoming(data, context, self.settings_inbox.len(), free)
                    });
                    if let Some(result) = result {
                        if let Some(reply) = result.reply {
                            let live = self
                                .settings_framing
                                .as_ref()
                                .is_some_and(|state| state.offer_is_live(&reply, context));
                            if live
                                && self.enqueue_with_origin(
                                    Outgoing {
                                        command: true,
                                        bytes: settings_framing::wrap(&reply),
                                    },
                                    0,
                                    now,
                                    SettingsOrigin::FramingOffer,
                                )
                                && let Some(state) = self.settings_framing.as_mut()
                            {
                                state.offer_pending(&reply, true);
                            }
                        }
                        if let Some(original) = result.complete {
                            if self.settings_inbox.len() < MAX_SETTINGS_INBOX {
                                self.settings_inbox.push_back(original);
                            } else {
                                self.dropped += 1;
                            }
                        }
                    }
                    None
                }
                (_, SETTINGS) => {
                    if data.len() <= paired_settings::auth::MAX_WIRE
                        && self.settings_inbox.len() < MAX_SETTINGS_INBOX
                    {
                        self.settings_inbox.push_back(data.to_vec());
                    } else {
                        self.dropped += 1;
                    }
                    // Never forward these application envelopes into SEDSnet,
                    // refresh liveness, or treat them as output commands.
                    None
                }
                (_, VOICE) if self.voice_available(now) => {
                    self.voice_seen = Some(now);
                    crate::radio_voice::receive(self.role, data);
                    None
                }

                (_, POSITION)
                    if data.len() == 39
                        && data[0] == if self.role == Role::Primary { 1 } else { 0 } =>
                {
                    if let Some(fix) = crate::antenna::decode_position(&data[1..]) {
                        crate::antenna::accept_remote_fix(fix);
                    }
                    None
                }
                (Role::Primary, READY) if data.len() == 8 => {
                    let session = u32::from_le_bytes(data[..4].try_into().ok()?);
                    let seq = u32::from_le_bytes(data[4..].try_into().ok()?);
                    if session != self.session {
                        return None;
                    }
                    // Presence is separate from the command lease: a delayed
                    // valid reply proves reception, not current readiness.
                    self.topology_peer_seen = Some(now);
                    if self.last_ready_sequence.is_some_and(|old| {
                        let delta = seq.wrapping_sub(old);
                        delta == 0 || delta > i32::MAX as u32
                    }) {
                        return None;
                    }
                    if self.sequence.wrapping_sub(seq) == 0 || self.sequence.wrapping_sub(seq) > 4 {
                        return None;
                    }
                    self.last_ready_sequence = Some(seq);
                    self.relay_seen = Some(now);
                    None
                }
                (Role::Rrls, HEALTH)
                    if data.len() == 9 && data[8] <= HEALTH_DIRECT | HEALTH_AV_BAY_ROUTED =>
                {
                    let session = u32::from_le_bytes(data[..4].try_into().ok()?);
                    let seq = u32::from_le_bytes(data[4..8].try_into().ok()?);
                    if self.primary_session == Some(session) {
                        let delta = seq.wrapping_sub(self.primary_sequence);
                        if delta == 0 || delta > i32::MAX as u32 {
                            return None;
                        }
                    } else if self
                        .health_received
                        .is_some_and(|v| now.saturating_sub(v) < LEASE_MS)
                    {
                        return None;
                    }
                    self.primary_session = Some(session);
                    self.primary_sequence = seq;
                    self.primary_direct = data[8] & HEALTH_DIRECT != 0;
                    self.primary_av_bay_routed = data[8] & HEALTH_AV_BAY_ROUTED != 0;
                    if self
                        .health_received
                        .is_none_or(|v| now.saturating_sub(v) >= LEASE_MS)
                    {
                        self.health_streak_since = Some(now);
                    }
                    self.health_received = Some(now);
                    if let Some(budget) = self.budget.as_mut() {
                        budget.health(session, seq, data[8] & HEALTH_DIRECT != 0, now);
                    }
                    // A takeover keeps its own queued AV-bay commands until it
                    // hands back.
                    if !self.active(now) && !self.takeover {
                        self.clear();
                    }
                    None
                }
                (Role::Rrls, STATION_STATE) => {
                    // Display only, and only the current primary's: its HEALTH
                    // session, never an older revision than one already shown.
                    // A takeover shows this station's own state.
                    let (session, revision, body) = crate::station_state::parse(data)?;
                    // The primary's radio test banner stays current through a
                    // takeover (a silent-primary test causes one).
                    if self.primary_session == Some(session)
                        && self.station_state_seen.is_none_or(|(seen_session, seen)| {
                            seen_session != session
                                || revision.wrapping_sub(seen) <= i32::MAX as u32
                        })
                    {
                        crate::station_state::observe_radio_test(body);
                    }
                    if self.takeover || self.primary_session != Some(session) {
                        return None;
                    }
                    if let Some((seen_session, seen)) = self.station_state_seen
                        && seen_session == session
                        && revision.wrapping_sub(seen) > i32::MAX as u32
                    {
                        return None;
                    }
                    self.station_state_seen = Some((session, revision));
                    crate::station_state::receive(body);
                    None
                }
                (_, HOST_CONTROL) => {
                    // Verify signatures in the bounded dedicated worker, never in a
                    // radio callback. This metadata grants no HEALTH/settings lease.
                    if data.len() <= crate::command_proxy::MAX_WIRE
                        && self.command_proxy_inbox.len() < 4
                    {
                        self.command_proxy_inbox.push_back(data.to_vec());
                    }
                    None
                }
                (Role::Primary, DOWN_DATA | DOWN_COMMAND) => {
                    self.topology_peer_seen = Some(now);
                    self.topology_relay_rx = Some(now);
                    Some(Outgoing {
                        command: kind == DOWN_COMMAND,
                        bytes: data.to_vec(),
                    })
                }
                (Role::Rrls, AV_BAY_DATA) => {
                    // Observe the direct uplink's independent SDT namespace
                    // before fallback; do not forward or manufacture traffic.
                    self.classify_namespace(data, true);
                    Some(Outgoing {
                        command: false,
                        bytes: data.to_vec(),
                    })
                }
                (Role::Rrls, UP_DATA | UP_COMMAND) => {
                    // The primary's network-variable writes pass here while
                    // relaying: show them on this RRLS at once.
                    if kind == UP_DATA && !self.takeover {
                        crate::primary_mirror::relayed_outputs::observe_frame(data);
                    }
                    let priority = if kind == UP_COMMAND {
                        254
                    } else {
                        self.classify_namespace(data, true).map_or(
                            if sedsnet::side_peek::is_side_transport_frame(data) {
                                254
                            } else {
                                128
                            },
                            |class| class.priority,
                        )
                    };
                    if self.active(now) && !self.hears_av_bay(now) {
                        self.relay_suppressed_no_av_bay =
                            self.relay_suppressed_no_av_bay.saturating_add(1);
                    } else if self.active(now) {
                        self.enqueue(
                            Outgoing {
                                command: true,
                                bytes: encode(
                                    if kind == UP_COMMAND {
                                        AV_BAY_COMMAND
                                    } else {
                                        AV_BAY_DATA
                                    },
                                    data,
                                ),
                            },
                            priority,
                            now,
                        );
                    }
                    (kind == UP_DATA).then(|| Outgoing {
                        command: false,
                        bytes: data.to_vec(),
                    })
                }
                _ => None,
            }
        } else {
            let frame_class = if !command {
                self.classify(payload)
            } else {
                None
            };
            if self.role == Role::Primary {
                // RF window advertisements are nine bytes; ground replies are seven.
                if command && payload.starts_with(b"RS\x01") && payload.len() == 9 {
                    self.direct(now);
                }
                // This radio's unwrapped, CRC-valid SDK traffic is the direct
                // AV-bay path. RRLS forwarding is always an RR envelope and
                // took the separate branch above. Lean v4 headers carry source
                // addresses, so display names (often @addr:...) cannot establish
                // physical link liveness. Valid metadata also renews it before
                // any sensor type or source identity has been learned.
                if !command && frame_class.is_some() {
                    self.direct(now);
                }
            } else {
                if (!command && frame_class.is_some())
                    || (command && payload.starts_with(b"RS\x01") && payload.len() == 9)
                {
                    self.av_bay_heard = Some(now);
                }
                // Display-only: the listener ingest decodes frames addressed
                // to the primary, which this station's router never delivers.
                if !command && !self.takeover {
                    crate::rrls_listener::observe(payload);
                    // Owners' ACKs of the primary's variable writes (relay)
                    // and the writes themselves (heard while listening).
                    crate::primary_mirror::relayed_outputs::observe_frame(payload);
                }
            }
            // RF's per-turn grid beacon is for this radio only: every ground
            // node hears it directly, and relayed it would arrive off the grid.
            let beacon = command && crate::comms::slot_grid::parse_beacon(payload).is_some();
            if self.role == Role::Rrls && self.active(now) && !beacon {
                let priority = if command {
                    254
                } else {
                    frame_class.map_or(
                        if sedsnet::side_peek::is_side_transport_frame(payload) {
                            254
                        } else {
                            128
                        },
                        |class| class.priority,
                    )
                };
                self.enqueue(
                    Outgoing {
                        command: true,
                        bytes: encode(if command { DOWN_COMMAND } else { DOWN_DATA }, payload),
                    },
                    priority,
                    now,
                );
            }
            // RRLS never answers the radio's scheduling windows itself.
            if command && self.role == Role::Rrls {
                None
            } else {
                Some(Outgoing {
                    command,
                    bytes: payload.to_vec(),
                })
            }
        }
    }
}
