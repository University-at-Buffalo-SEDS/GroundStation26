//! `Mesh` budget negotiation and settings framing.

use super::*;

impl Mesh {
    pub(super) fn secure_budget_nonce() -> Option<budget_negotiation::Nonce> {
        let mut bytes = [0; 16];
        ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut bytes).ok()?;
        budget_negotiation::Nonce::new(bytes)
    }
    pub(crate) fn enable_budget(&mut self, expected: budget_negotiation::Profile) {
        self.enable_budget_with_entropy(expected, Self::secure_budget_nonce);
    }
    pub(crate) fn enable_budget_with_entropy(
        &mut self,
        expected: budget_negotiation::Profile,
        entropy: fn() -> Option<budget_negotiation::Nonce>,
    ) {
        self.budget_requested = true;
        self.budget_profile = Some(expected);
        self.budget = budget_negotiation::Driver::new(
            self.role == Role::Primary,
            self.session,
            expected,
            entropy,
        );
        if self.budget.is_none() {
            log::warn!(
                "Recovery budget requested but initialization failed; retaining conservative role share"
            );
        }
    }
    pub(crate) fn note_budget_effective(
        &mut self,
        actual: Option<crate::comms::EffectiveRadioBudget>,
    ) {
        self.budget_actual = actual;
    }
    pub(crate) fn budget_expected_profile(&self) -> Option<budget_negotiation::Profile> {
        self.budget
            .as_ref()
            .map(|b| b.expected())
            .or(self.budget_profile)
    }
    #[cfg(all(test, target_os = "linux"))]
    pub(crate) fn budget_transport_fault_for_test(&self) -> bool {
        self.budget_transport_fault
    }
    #[cfg(all(test, target_os = "linux"))]
    pub(crate) fn queued_budget_for_test(&self) -> Option<(Vec<u8>, bool)> {
        self.queue
            .iter()
            .find(|q| Self::budget_kind(&q.frame.bytes))
            .map(|q| (q.frame.bytes.clone(), q.budget_ever_reserved()))
    }
    pub(crate) fn budget_effective_transport(&mut self, matches: bool) -> bool {
        if !matches {
            if !self.budget_transport_fault {
                log::warn!(
                    "Recovery budget negotiation blocked: effective UART/capacity tuple differs from validated profile"
                );
            }
            self.budget_transport_fault = true;
            if let Some(budget) = self.budget.as_mut() {
                budget.fail_closed();
            }
            return false;
        }
        if self.budget_transport_fault {
            let Some(expected) = self.budget_expected_profile() else {
                return false;
            };
            let Some(budget) = budget_negotiation::Driver::new(
                self.role == Role::Primary,
                self.session,
                expected,
                Self::secure_budget_nonce,
            ) else {
                return false;
            };
            self.budget = Some(budget);
            self.budget_transport_fault = false;
        }
        true
    }
    pub(super) fn budget_kind(bytes: &[u8]) -> bool {
        matches!(
            kind_of(bytes),
            Some(BUDGET_CONTROL) | Some(RF_PROFILE_CONTROL)
        )
    }
    pub(super) fn poll_budget(&mut self, now: u64) {
        let Some(mut state) = self.budget.take() else {
            return;
        };
        state.share(now);
        let mut removed = 0usize;
        let mut expired = 0u64;
        self.queue.retain(|q| {
            let is_budget = Self::budget_kind(&q.frame.bytes);
            let too_old = is_budget && (now < q.at || now.saturating_sub(q.at) > 8_000);
            if is_budget && (too_old || !state.valid(&q.frame.bytes, now)) {
                removed += q.frame.bytes.len();
                expired += u64::from(too_old);
                false
            } else {
                true
            }
        });
        self.bytes -= removed;
        self.dropped = self.dropped.saturating_add(expired);
        for queued in &mut self.queue {
            if !queued.budget_ever_reserved()
                && let Some(frame) = state.refresh_unreserved_revoke(&queued.frame.bytes, now)
            {
                debug_assert_eq!(queued.frame.bytes.len(), frame.wire().len());
                queued.frame.bytes.copy_from_slice(frame.wire());
            }
        }
        if !self.budget_inflight
            && !self.queue.iter().any(|q| Self::budget_kind(&q.frame.bytes))
            && let Some(frame) = state.prepare(now)
        {
            self.enqueue(
                Outgoing {
                    command: true,
                    bytes: frame.wire().to_vec(),
                },
                // Protected selection only: normal paid Capacity readiness still
                // applies; these frames carry no command or fairness credit.
                254,
                now,
            );
        }
        self.budget = Some(state);
    }
    pub(super) fn budget_committed(&mut self, frame: &Outgoing, sent: bool) {
        if sent
            && let Some((HEALTH, payload)) = decode(&frame.bytes)
            && payload.len() == 9
            && payload[8] <= HEALTH_DIRECT | HEALTH_AV_BAY_ROUTED
        {
            let now = self.now();
            if let Some(state) = self.budget.as_mut() {
                state.full_health_written(
                    u32::from_le_bytes(payload[..4].try_into().unwrap()),
                    u32::from_le_bytes(payload[4..8].try_into().unwrap()),
                    payload[8] & HEALTH_DIRECT != 0,
                    now,
                );
            }
        }
        if Self::budget_kind(&frame.bytes) {
            let now = self.now();
            if let Some(state) = self.budget.as_mut() {
                state.committed(&frame.bytes, now, sent);
            }
        }
    }
    pub(crate) fn enable_settings_framing(&mut self) {
        self.settings_framing = Some(Box::new(settings_framing::State::new(
            self.role == Role::Primary,
        )));
    }
    pub(super) fn settings_context(&self, now: u64) -> settings_framing::Context {
        settings_framing::Context {
            mesh_ms: now,
            continuous_ms: continuous_clock::now(now),
            session: self.operating_mode_session(now),
            sequence: if self.role == Role::Primary {
                self.sequence.wrapping_sub(1)
            } else {
                self.primary_sequence
            },
            peer_fresh: self.settings_available(now) || self.pairing_peer_fresh(now),
        }
    }
    /// An unpaired standby RRLS sends no READY and holds no authenticated
    /// settings presence, so without this the primary's framing layer failed
    /// closed on the first pairing reply too large for one frame (BUNDLE) and
    /// silently dropped it on every REVEAL retry.
    pub(super) fn pairing_peer_fresh(&self, now: u64) -> bool {
        self.pairing_peer_seen
            .is_some_and(|last| now >= last && now - last < PAIRING_PEER_AGE_MS)
    }
    /// The pairing worker took a station-pairing frame from the peer.
    pub(crate) fn note_pairing_peer(&mut self, now: u64) {
        self.pairing_peer_seen = Some(self.pairing_peer_seen.map_or(now, |old| old.max(now)));
    }
    pub(super) fn observe_settings_framing(&mut self, now: u64) {
        let context = self.settings_context(now);
        if let Some(state) = self.settings_framing.as_mut() {
            state.observe(context);
        }
    }
    pub(super) fn settings_reserved_bytes(&self) -> usize {
        if let Some(state) = self.settings_framing.as_ref() {
            state.reserved_bytes() + self.settings_inbox.iter().map(Vec::capacity).sum::<usize>()
        } else {
            0
        }
    }
    pub(super) fn settings_parent(&self, queued: &Queued) -> bool {
        kind_of(&queued.frame.bytes) == Some(SETTINGS)
            && self
                .settings_framing
                .as_ref()
                .is_some_and(|state| state.owns(settings_framing::OwnerId::of(&queued.frame.bytes)))
    }
    pub(super) fn retire_settings_parent(&mut self, queued: &Queued) {
        if queued.settings_origin == SettingsOrigin::FramingOffer
            && let Some((_, body)) = decode(&queued.frame.bytes)
            && let Some(state) = self.settings_framing.as_mut()
        {
            state.offer_pending(body, false);
        }
        if kind_of(&queued.frame.bytes) == Some(SETTINGS)
            && let Some(state) = self.settings_framing.as_mut()
        {
            state.retire(settings_framing::OwnerId::of(&queued.frame.bytes));
        }
    }
    pub(super) fn prepare_settings_physical(&mut self, tx: &mut Transmission, now: u64) -> bool {
        if !self.settings_parent(&tx.queued) {
            return true;
        }
        let context = self.settings_context(now);
        let Some((SETTINGS, inner)) = decode(&tx.queued.frame.bytes) else {
            return false;
        };
        let Some(physical) = self.settings_framing.as_mut().and_then(|state| {
            state.physical(
                inner,
                settings_framing::OwnerId::of(&tx.queued.frame.bytes),
                context,
            )
        }) else {
            return false;
        };
        tx.settings_action = Some(physical.action);
        if physical.action != settings_framing::Action::Legacy {
            let bytes = settings_framing::wrap(&physical.body);
            assert!(bytes.len() + 4 <= settings_framing::QUANTUM);
            tx.physical = Some(Outgoing {
                command: true,
                bytes,
            });
        }
        true
    }
    pub(crate) fn note_settings_physical_prefix(&mut self, tx: &Transmission, accepted: usize) {
        if tx.settings_action.is_some()
            && let Some(action) = tx.settings_action
            && let Some(state) = self.settings_framing.as_mut()
        {
            state.note_accepted_prefix(
                settings_framing::OwnerId::of(&tx.queued.frame.bytes),
                accepted,
                action,
            );
        }
    }
    pub(crate) fn note_settings_counted_drain(
        &mut self,
        tx: &Transmission,
        model_stop_us: Option<u64>,
    ) {
        let Some(action) = tx.settings_action else {
            return;
        };
        let context = self.settings_context(self.now());
        let Some(now) = context.continuous_ms else {
            if let Some(s) = self.settings_framing.as_mut() {
                s.observe(context);
            }
            return;
        };
        // Compare model timestamps only with model timestamps; add the
        // remaining serialization DURATION to local continuous time.
        let remaining =
            model_stop_us.map_or(0, |us| us.div_ceil(1000).saturating_sub(context.mesh_ms));
        let Some(complete) = now.checked_add(remaining) else {
            return;
        };
        if let Some(s) = self.settings_framing.as_mut() {
            s.note_counted_drain(
                settings_framing::OwnerId::of(&tx.queued.frame.bytes),
                action,
                complete,
            );
        }
    }
}
