//! Two stations over their radio meshes: every pairing frame goes through the
//! real settings queue on the sender and the settings inbox on the receiver,
//! the way `manage.rs` drives them, with frames lost on the air.
use super::*;
use crate::rrls::{Mesh, Role};

struct Station {
    mesh: Mesh,
    exchange: Exchange,
    pending: std::collections::VecDeque<Vec<u8>>,
    saved: Option<Bundle>,
}
impl Station {
    fn new(role: Role, side: Side, session: u32) -> Self {
        Self {
            mesh: Mesh::new(role, session),
            exchange: Exchange::new(side),
            pending: Default::default(),
            saved: None,
        }
    }
    /// One worker tick, as in `manage::start`.
    fn tick(&mut self, now: u64) {
        let frames: Vec<_> = (0..4)
            .filter_map(|_| self.mesh.take_station_pairing())
            .collect();
        let link = self.mesh.settings_available(now);
        let mut out = Vec::new();
        for frame in frames {
            let effects = self.exchange.receive(&frame, now);
            out.extend(effects.send);
            if effects.save.is_some() {
                assert!(self.saved.is_none(), "saved twice");
                self.saved = effects.save;
            }
        }
        out.extend(self.exchange.poll(now, link).send);
        self.pending.extend(out);
        while let Some(frame) = self.pending.front() {
            if !self.mesh.queue_station_pairing(frame, now) {
                break;
            }
            self.pending.pop_front();
        }
    }
}
/// Put everything `from` has queued on the air; `lose` drops some frames.
fn air(from: &mut Mesh, to: &mut Mesh, now: u64, lose: &mut impl FnMut() -> bool) {
    while let Some(tx) = from.begin_transmission(now) {
        let bytes = tx.frame().bytes.clone();
        from.finish_transmission(tx, true);
        if !lose() {
            to.incoming(true, &bytes, now);
        }
    }
}

fn pair_over_the_air(typed: &str) -> (Station, Station) {
    let mut primary = Station::new(Role::Primary, Side::Primary, 11);
    let mut rrls = Station::new(Role::Rrls, Side::Rrls, 22);
    primary
        .exchange
        .start_with_code("7K3M-9QXA", "https://gs.local", 0);
    rrls.exchange
        .join(typed, Some("http://rrls.local:3000"), 0)
        .unwrap();
    // Lose the primary's first two frames and the RRLS's second one.
    let (mut down, mut up) = (0, 0);
    let mut now = 0;
    while now < 60_000 && (primary.saved.is_none() || rrls.saved.is_none()) {
        now += 250;
        // The RRLS hears the primary's HEALTH, so it may send settings.
        let health = primary.mesh.health_frame_for_test(true);
        rrls.mesh.incoming(true, &health, now);
        primary.tick(now);
        rrls.tick(now);
        air(&mut primary.mesh, &mut rrls.mesh, now, &mut || {
            down += 1;
            down <= 2
        });
        air(&mut rrls.mesh, &mut primary.mesh, now, &mut || {
            up += 1;
            up == 2
        });
        if rrls
            .exchange
            .view(now)
            .is_some_and(|v| v.phase == Phase::Failed)
        {
            break;
        }
    }
    (primary, rrls)
}

#[test]
fn two_stations_pair_over_a_lossy_radio_with_the_entered_code() {
    let (primary, rrls) = pair_over_the_air("7k3m 9qxa");
    let (a, b) = (primary.saved.unwrap(), rrls.saved.unwrap());
    assert_eq!(a.seed, b.seed);
    assert_eq!(a.installation_id, b.installation_id);
    assert_eq!(a.peer_url, "http://rrls.local:3000");
    assert_eq!(b.peer_url, "https://gs.local");
}

#[test]
fn two_stations_with_a_mistyped_code_save_nothing() {
    let (primary, rrls) = pair_over_the_air("7K3M-9QXB");
    assert!(primary.saved.is_none() && rrls.saved.is_none());
    assert_eq!(rrls.exchange.view(60_000).unwrap().phase, Phase::Failed);
    assert_eq!(
        primary.exchange.view(60_000).unwrap().phase,
        Phase::ShowCode,
        "the primary keeps the code for another attempt"
    );
}
