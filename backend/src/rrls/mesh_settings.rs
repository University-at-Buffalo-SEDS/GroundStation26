//! `Mesh` command proxy, settings, pairing, launch clock, mode and voice queues.

use super::*;

impl Mesh {
    #[cfg(test)]
    pub(crate) fn pop(&mut self, now: u64) -> Option<Outgoing> {
        let transmission = self.begin_transmission(now)?;
        self.finish_transmission(transmission, true)
    }
    /// Only the authenticated settings runtime calls this after verifying an
    /// installation signature. Raw mesh reception never establishes presence.
    pub fn authenticated_settings_peer(&mut self, now: u64) {
        self.settings_peer_seen = Some(now);
    }
    /// Primary only: the RRLS sent a station-mode or command-capability frame
    /// that its worker verified (pairing signature, or the mesh session for an
    /// unpaired mode display). Topology presence only; it grants no relay,
    /// settings or command lease and sends nothing.
    pub(crate) fn note_verified_peer(&mut self, now: u64) {
        if self.role == Role::Primary {
            self.topology_peer_seen = Some(self.topology_peer_seen.map_or(now, |old| old.max(now)));
        }
    }
    /// RRLS only: the primary's HEALTH is fresh and reports its own direct
    /// link, so this station is not relaying and spare air exists for a
    /// bounded observation refresh.
    pub(crate) fn observation_refresh_allowed(&self, now: u64) -> bool {
        self.role == Role::Rrls
            && self.primary_direct
            && !self.active(now)
            && self
                .health_received
                .is_some_and(|last| now.saturating_sub(last) < LEASE_MS)
    }
    /// Link freshness only; signed proxy capability and actor policy remain independent.
    pub(crate) fn command_proxy_transport(
        &self,
        now: u64,
    ) -> Option<crate::command_proxy::Transport> {
        // The paired control link outlasts the 2 s relay lease: a relaying RRLS
        // hears the primary through hidden-node collisions with the AV bay and
        // misses runs of HEALTH frames. Its view extrapolates the primary's
        // sequence conservatively, so the 2 s freshness window
        // (command_proxy SEQUENCE_WINDOW) still measures real time.
        if self.role == Role::Primary {
            return Some(crate::command_proxy::Transport {
                session: self.operating_mode_session(now)?,
                sequence: self.sequence,
            });
        }
        let last = self.health_received?;
        let silent = now.checked_sub(last).filter(|age| *age < PROXY_LEASE_MS)?;
        Some(crate::command_proxy::Transport {
            session: self.primary_session?,
            sequence: self
                .primary_sequence
                .wrapping_add((silent / PROXY_HEALTH_PERIOD_BOUND_MS) as u32),
        })
    }
    pub(crate) fn queue_command_proxy(&mut self, payload: &[u8], now: u64) -> bool {
        // An expired HOST_CONTROL left in the queue (expiry is applied when a
        // frame is selected) must not refuse the next one.
        if let Some(index) = self.queue.iter().position(|queued| {
            kind_of(&queued.frame.bytes) == Some(HOST_CONTROL) && self.queued_expired(queued, now)
        }) {
            let old = self.queue.remove(index).unwrap();
            self.bytes -= old.frame.bytes.len();
            self.dropped += 1;
        }
        if payload.len() > crate::command_proxy::MAX_WIRE
            || crate::command_proxy::wire_boundary(payload).is_none()
            || self.queue.len() + usize::from(self.active_frame_count) >= MAX_FRAMES
            || self.bytes + payload.len() + RR_CRC_OVERHEAD > MAX_BYTES
            || self
                .queue
                .iter()
                .any(|queued| kind_of(&queued.frame.bytes) == Some(HOST_CONTROL))
        {
            return false;
        }
        // Independent bounded operator control, below owner/HEALTH receipts255.
        // No extra capacity, eviction, or lease/presence renewal is introduced.
        self.enqueue(
            Outgoing {
                command: true,
                bytes: encode(HOST_CONTROL, payload),
            },
            254,
            now,
        );
        true
    }
    pub(crate) fn take_command_proxy(&mut self) -> Option<Vec<u8>> {
        self.command_proxy_inbox.pop_front()
    }
    /// Display metadata only: never grants settings authentication or control.
    pub(crate) fn operating_mode_session(&self, now: u64) -> Option<u32> {
        match self.role {
            Role::Primary => Some(self.session),
            Role::Rrls => self
                .health_received
                .filter(|last| now >= *last && now - *last < LEASE_MS)
                .and(self.primary_session),
        }
    }
    /// The link the station-mode worker follows: (connected, session). A
    /// relaying RRLS misses runs of HEALTH to hidden-node collisions; like
    /// its paired control link (command_proxy_transport) it keeps the
    /// primary's session for PROXY_LEASE_MS rather than dropping the
    /// verified mode at each 2 s gap. A different session still replaces it
    /// only through accepted HEALTH. The primary is unchanged.
    pub(crate) fn mode_sync_link(&self, now: u64) -> (bool, Option<u32>) {
        if self.role == Role::Primary {
            return (
                self.settings_available(now),
                self.operating_mode_session(now),
            );
        }
        let fresh = self
            .health_received
            .is_some_and(|last| now >= last && now - last < PROXY_LEASE_MS);
        (
            fresh || self.settings_available(now),
            if fresh { self.primary_session } else { None },
        )
    }
    pub fn settings_available(&self, now: u64) -> bool {
        let radio_seen = match self.role {
            Role::Primary => self.relay_seen,
            Role::Rrls => self.health_received,
        };
        radio_seen.is_some_and(|last| now >= last && now - last < LEASE_MS)
            || self
                .settings_peer_seen
                .is_some_and(|last| now >= last && now - last < SETTINGS_PEER_AGE_MS)
    }
    /// One pending low-priority frame; no eviction of commands, GPS, voice or
    /// telemetry to admit settings. Caller retains its frame on backpressure.
    pub fn queue_settings(&mut self, payload: &[u8], now: u64) -> bool {
        self.queue_settings_inner(payload, now, false)
    }
    /// Only the mode worker's validated query replies use this admission.
    /// It does not grant general settings presence, liveness or a command lease.
    pub(crate) fn queue_operating_mode_reply(&mut self, payload: &[u8], now: u64) -> bool {
        if !self.queue_settings_inner(payload, now, self.role == Role::Primary) {
            return false;
        }
        self.queue
            .back_mut()
            .expect("accepted settings owner")
            .settings_origin = SettingsOrigin::Reply;
        true
    }
    pub(super) fn queue_settings_inner(
        &mut self,
        payload: &[u8],
        now: u64,
        mode_reply: bool,
    ) -> bool {
        if !(mode_reply || self.settings_available(now))
            || payload.len() > paired_settings::auth::MAX_WIRE
            || self.queue.len() + usize::from(self.active_frame_count) >= MAX_FRAMES
            || self.bytes + payload.len() + RR_CRC_OVERHEAD > MAX_BYTES
            || self.queue.iter().any(|q| {
                kind_of(&q.frame.bytes) == Some(SETTINGS)
                    && q.settings_origin != SettingsOrigin::Background
            })
        {
            return false;
        }
        let context = self.settings_context(now);
        let original = Outgoing {
            command: true,
            bytes: encode(SETTINGS, payload),
        };
        let owner = settings_framing::OwnerId::of(&original.bytes);
        let lifetime = if mode_reply || crate::station_mode::recognizes(payload) {
            5_000
        } else if crate::launch_clock_sync::recognizes(payload) {
            30_000
        } else {
            5_000
        };
        let profile = crate::comms::rfd_profile::active();
        let usable = profile.map_or(32_000, |p| p.transport.usable_air_bps);
        let default_share = profile.map_or(25, |p| p.transport.host_default_share_percent as u8);
        let share = self.recovery_air_share(now).unwrap_or(default_share);
        let local_bytes_per_second = usable * u64::from(share) / 800;
        // Conservative existing peer rates: Primary may use15%, standby RRLS25%.
        let peer_min_bytes_per_second =
            usable * if self.role == Role::Primary { 25 } else { 15 } / 800;
        // Pairing frames (at most ~270 B) always travel whole. A probe that
        // gets no OFFER costs PROBE_MS plus a 30 s legacy cooldown per step,
        // which stalled BUNDLE and DONE past the pairing window.
        let pairing = crate::station_pairing::exchange::recognizes(payload);
        if let Some(state) = self.settings_framing.as_mut().filter(|_| !pairing) {
            let own = local_bytes_per_second;
            let peer = peer_min_bytes_per_second;
            if state.admit(payload, owner, now, lifetime, context, own, peer)
                == settings_framing::Admission::Busy
            {
                return false;
            }
        }
        let before = self.queue.len();
        self.enqueue(original, 0, now);
        let admitted = self.queue.len() > before;
        if admitted {
            self.queue
                .back_mut()
                .expect("accepted SETTINGS parent")
                .settings_origin = if mode_reply {
                SettingsOrigin::Reply
            } else {
                SettingsOrigin::Settings
            };
        } else if let Some(state) = self.settings_framing.as_mut() {
            state.cancel_unadmitted(owner);
        }
        admitted
    }
    pub fn take_settings(&mut self) -> Option<Vec<u8>> {
        let index = self.settings_inbox.iter().position(|wire| {
            !crate::station_mode::recognizes(wire)
                && !crate::launch_clock_sync::recognizes(wire)
                && !crate::station_pairing::exchange::recognizes(wire)
                && !crate::recovery_search::peer_sync::wire::recognizes(wire)
        })?;
        self.settings_inbox.remove(index)
    }
    /// Recovery search sync frames (`recovery_search::peer_sync`).
    pub(crate) fn take_recovery_search(&mut self) -> Option<Vec<u8>> {
        let index = self
            .settings_inbox
            .iter()
            .position(|wire| crate::recovery_search::peer_sync::wire::recognizes(wire))?;
        self.settings_inbox.remove(index)
    }
    pub(crate) fn take_station_pairing(&mut self) -> Option<Vec<u8>> {
        let index = self
            .settings_inbox
            .iter()
            .position(|wire| crate::station_pairing::exchange::recognizes(wire))?;
        self.settings_inbox.remove(index)
    }
    /// UI pairing frames. The RRLS asks while it hears the primary; the primary
    /// answers the same way it answers mode queries, since a standby RRLS is
    /// otherwise silent. Grants no settings presence, lease or control.
    pub(crate) fn queue_station_pairing(&mut self, payload: &[u8], now: u64) -> bool {
        if !crate::station_pairing::exchange::recognizes(payload) {
            return false;
        }
        if self.role == Role::Primary {
            self.queue_operating_mode_reply(payload, now)
        } else {
            self.queue_settings(payload, now)
        }
    }
    pub(crate) fn take_launch_clock(&mut self) -> Option<Vec<u8>> {
        let index = self
            .settings_inbox
            .iter()
            .position(|wire| crate::launch_clock_sync::recognizes(wire))?;
        self.settings_inbox.remove(index)
    }
    pub(crate) fn take_operating_mode(&mut self) -> Option<Vec<u8>> {
        let index = self
            .settings_inbox
            .iter()
            .position(|wire| crate::station_mode::recognizes(wire))?;
        self.settings_inbox.remove(index)
    }
    /// Recovery search sync (`recovery_search::peer_sync`): the lowest
    /// traffic on the link. One frame at a time, admitted only into free
    /// queue room (it never evicts anything) and without settings framing;
    /// it is sent only when nothing else waits and voice is quiet
    /// (`background_ready`), and evicted first when room is needed. The
    /// primary may answer a verified request without settings presence, as
    /// for mode replies; neither grants presence, a lease or control.
    pub(crate) fn queue_background(&mut self, payload: &[u8], now: u64) -> bool {
        if !crate::recovery_search::peer_sync::wire::recognizes(payload)
            || payload.len() > crate::recovery_search::peer_sync::wire::MAX_WIRE
            || (self.role == Role::Rrls && !self.settings_available(now))
            || self.queue.len() + usize::from(self.active_frame_count) + 1 >= MAX_FRAMES
            || self.bytes + payload.len() + RR_CRC_OVERHEAD + self.settings_reserved_bytes()
                > MAX_BYTES
            || self
                .queue
                .iter()
                .any(|q| q.settings_origin == SettingsOrigin::Background)
        {
            return false;
        }
        self.enqueue_with_origin(
            Outgoing {
                command: true,
                bytes: encode(SETTINGS, payload),
            },
            0,
            now,
            SettingsOrigin::Background,
        )
    }
    /// Higher traffic is waiting or in flight, or voice is live: background
    /// work should back off.
    pub(crate) fn background_busy(&self, now: u64) -> bool {
        self.active_transmission.is_some()
            || self
                .queue
                .iter()
                .any(|q| q.settings_origin != SettingsOrigin::Background)
            || self.voice_recent(now)
    }
    fn voice_recent(&self, now: u64) -> bool {
        self.voice_seen
            .is_some_and(|at| now.saturating_sub(at) < BACKGROUND_VOICE_QUIET_MS)
    }
    /// The background frame to send now: only when nothing else is eligible
    /// (the caller's selection found none) and voice is quiet.
    pub(super) fn background_ready(&self, now: u64) -> Option<usize> {
        if self.voice_recent(now) {
            return None;
        }
        self.queue
            .iter()
            .position(|q| q.settings_origin == SettingsOrigin::Background)
    }
    pub fn voice_available(&self, now: u64) -> bool {
        self.voice_enabled
            && match self.role {
                Role::Primary => self
                    .relay_seen
                    .is_some_and(|last| now.saturating_sub(last) < LEASE_MS),
                Role::Rrls => self
                    .health_received
                    .is_some_and(|last| now.saturating_sub(last) < LEASE_MS),
            }
    }
    /// Voice may be sent: the link is fresh and this station's airtime share
    /// leaves room for commands and telemetry.
    pub fn voice_sendable(&self, now: u64) -> bool {
        self.voice_available(now)
            && (self.role == Role::Rrls
                || self
                    .recovery_air_share(now)
                    .is_none_or(|share| share >= crate::radio_voice::MIN_SENDER_SHARE_PERCENT))
    }
    pub fn queue_voice(&mut self, payload: &[u8], now: u64) {
        if !self.voice_sendable(now) || payload.len() > crate::radio_voice::MAX_PACKET {
            return;
        }
        while self
            .queue
            .iter()
            .filter(|q| kind_of(&q.frame.bytes) == Some(VOICE))
            .count()
            >= VOICE_QUEUE
        {
            let index = self
                .queue
                .iter()
                .position(|q| kind_of(&q.frame.bytes) == Some(VOICE))
                .unwrap();
            let old = self.queue.remove(index).unwrap();
            self.bytes -= old.frame.bytes.len();
            self.dropped += 1;
        }
        self.voice_seen = Some(now);
        self.enqueue(
            Outgoing {
                command: true,
                bytes: encode(VOICE, payload),
            },
            1,
            now,
        );
    }
    pub(super) fn classify(&mut self, bytes: &[u8]) -> Option<FrameClass> {
        self.classify_namespace(bytes, false)
    }
}
