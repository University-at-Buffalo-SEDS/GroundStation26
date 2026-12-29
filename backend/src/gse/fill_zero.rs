//! The zero warning before a fill (Rylan, msg182, 2026-12-09: "the auto zero
//! should not be done, only warn but allow me to proceed past it").
//!
//! Start fill of a new fill (no nitrous fill session yet) looks at the 50 kg
//! cell's last seconds: when it reads more than [`MAX_OFFSET_KG`] from zero,
//! or moved by more than [`MAX_SPREAD_KG`], the press needs the operator's
//! Continue. The station serves the question with the Start fill control
//! (action policy `confirm`, id [`CONFIRM_ID`]) and refuses the plain press
//! while it applies; the confirmed press always continues. It is a warning,
//! never an interlock: nothing is zeroed or corrected, and no target, stop,
//! abort or Launch decision uses it. A resumed fill is never asked (its tank
//! holds nitrous), and a missing reading is the fresh-mass refusal's case.
//! While the station's automatic zero before a fill is switched on, that zero
//! takes the cell's offset (or refuses the fill) and nothing is asked.
use super::*;
use crate::sequences::CommandConfirm;

/// Largest reading (kg, either way) taken as zero before a fill.
pub(crate) const MAX_OFFSET_KG: f32 = 0.2;
/// Largest movement (kg) of a steady cell over the last seconds.
pub(crate) const MAX_SPREAD_KG: f32 = 0.5;
/// Sent back with the confirmed Start fill (`{"command":"StartFill","confirm":id}`).
pub(crate) const CONFIRM_ID: &str = "fill_zero_continue";

/// What the 50 kg cell showed over the last seconds.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Reading {
    pub(crate) average_kg: f32,
    pub(crate) spread_kg: f32,
}

pub(crate) fn reading(rt: &Runtime) -> Option<Reading> {
    let now = rt.now();
    rt.mass_lock.reading(now)?;
    let (mut n, mut sum, mut low, mut high) = (0u32, 0f32, f32::INFINITY, f32::NEG_INFINITY);
    for value in rt.mass_lock.window(now) {
        n += 1;
        sum += value;
        low = low.min(value);
        high = high.max(value);
    }
    (n > 0).then(|| Reading {
        average_kg: sum / n as f32,
        spread_kg: high - low,
    })
}

/// The question, when the reading asks one. Rounded to 0.1 kg, so that the
/// policy does not change with every reading.
pub(crate) fn assess(reading: Reading, tank_may_hold_nitrous: bool) -> Option<CommandConfirm> {
    let offset = !(reading.average_kg.abs() <= MAX_OFFSET_KG);
    let unsteady = !(reading.spread_kg <= MAX_SPREAD_KG);
    if !offset && !unsteady {
        return None;
    }
    let shown = (reading.average_kg * 10.0).round() / 10.0;
    let shown = if shown == 0.0 { 0.0 } else { shown };
    let mut message = format!(
        "The 50 kg cell reads {shown:+.1} kg before this fill{}.",
        if tank_may_hold_nitrous {
            ", and the tank may not be empty"
        } else {
            " with the tank expected empty"
        }
    );
    if unsteady {
        message += &format!(
            " The reading is not steady: it moved by {:.1} kg in the last {} s.",
            (reading.spread_kg * 10.0).round() / 10.0,
            mass_lock::WINDOW_MS / 1000
        );
    }
    if offset && !tank_may_hold_nitrous {
        let word = if reading.average_kg > 0.0 {
            "LESS"
        } else {
            "MORE"
        };
        message += &format!(
            " If the tank is empty, it will hold about {:.1} kg {word} nitrous than shown, at the target and at the {} kg fill mass limit alike.",
            shown.abs(),
            mass_lock::FILL_MASS_LIMIT_KG
        );
    }
    message += " Nothing is zeroed or corrected: Continue starts the fill with this zero; Back sends nothing (zero the cell first if the tank is empty).";
    Some(CommandConfirm {
        id: CONFIRM_ID.into(),
        title: "Zero not confirmed".into(),
        message,
        button: "Continue with this zero".into(),
    })
}

/// The tank may hold nitrous: Nitrous open or opening, a fill session kept,
/// Nitrous open or a fill since the last empty-tank checkout, the fill mass
/// lock on, or the tank pressure fresh above the empty-tank limit. A missing
/// pressure is counted as "may".
pub(crate) fn tank_may_hold_nitrous(state: &AppState, rt: &Runtime) -> bool {
    nitrous_reason(state, rt).is_some()
}

/// Why the tank may hold nitrous, for the operator (None: it is empty by
/// every sign the station has). The pressure limit is
/// `overpressure::TRUST_ZERO_PSI` (30 psi): the tank PT reads an empty tank
/// with up to 20 psi of noise.
pub(crate) fn nitrous_reason(state: &AppState, rt: &Runtime) -> Option<String> {
    use crate::rocket_commands::ActuatorBoardCommands as A;
    let now = rt.now();
    let fresh = |s: &Option<Sample>| {
        s.as_ref()
            .filter(|s| s.at_ms <= now && now - s.at_ms <= 2_000 && s.value.is_finite())
            .map(|s| s.value)
    };
    let pressure = fresh(&rt.valve_pressure).or_else(|| fresh(&rt.pressure));
    if rt.valves[4].is_some_and(|v| v.open)
        || state.get_pending_umbilical_valve_state(A::NitrousOpen as u8) == Some(true)
    {
        return Some("Nitrous is open".into());
    }
    if rt.engine.nitrous_session() || rt.mass_lock.filled() {
        return Some(
            "Nitrous was open or a fill ran since the tank was last shown empty: a completed vent (after the tank PT read 100 psi or more and decayed, no faster than 5 s from 100 psi or more to 30 psi or less, Vent open and every tank PT sample at or below 30 psi for 60 s with no gap over 1 s, the 50 kg cell watched and within 0.5 kg of zero the same minute), a nitrogen test the engine itself passed on an empty-tank baseline at or below 30 psi (never a restored pass), or the operator's reset of the operation checks"
                .into(),
        );
    }
    if rt.mass_lock.locked() {
        return Some("the fill mass limit is locked".into());
    }
    match pressure {
        None => Some("the tank pressure is not known".into()),
        Some(psi) if psi > overpressure::TRUST_ZERO_PSI => Some(format!(
            "the tank pressure reads {psi:.0} psi, above {:.0} psi",
            overpressure::TRUST_ZERO_PSI
        )),
        Some(_) => None,
    }
}

/// Before a fill: the reason the station's automatic zero is not taken now
/// (Rylan, msg559: never zero away nitrous left in the tank). Takes the GSE
/// lock.
pub(crate) fn automatic_zero_refusal(state: &AppState) -> Option<String> {
    let rt = state.gse.lock().unwrap();
    nitrous_reason(state, &rt)
}

/// Whether the station's own automatic zero before a fill is on. Read before
/// the GSE lock is taken (never inside it).
pub(crate) fn automatic_zero_on(state: &AppState) -> bool {
    state.auto_zero.lock().unwrap().settings().enabled
}

/// The question Start fill asks now, if any. `rt` is held by the caller;
/// `automatic_zero_on` was read before it. While the station's own automatic
/// zero before a fill is on, it zeroes the cell itself (or refuses the fill)
/// and asks nothing.
pub(crate) fn warning(
    state: &AppState,
    rt: &Runtime,
    automatic_zero_on: bool,
) -> Option<CommandConfirm> {
    if automatic_zero_on || rt.engine.nitrous_session() || rt.engine.active() {
        return None;
    }
    assess(reading(rt)?, tank_may_hold_nitrous(state, rt))
}

/// At admission: the refusal for a Start fill sent without the operator's
/// Continue while the warning applies. None when it does not, or carries it.
pub(crate) fn start_refusal(
    state: &AppState,
    cmd: &TelemetryCommand,
    confirmed: Option<&str>,
) -> Option<String> {
    if !matches!(
        cmd,
        TelemetryCommand::StartFill | TelemetryCommand::FillWithRecording { .. }
    ) || confirmed == Some(CONFIRM_ID)
    {
        return None;
    }
    let automatic_zero_on = automatic_zero_on(state);
    let question = {
        let rt = state.gse.lock().unwrap();
        warning(state, &rt, automatic_zero_on)
    }?;
    Some(format!(
        "{}: {} Answer the question in the app (Start fill shows it) to continue.",
        question.title, question.message
    ))
}

/// The Start fill control carries the question while it applies.
pub(super) fn decorate_policy(
    state: &AppState,
    rt: &Runtime,
    automatic_zero_on: bool,
    policy: &mut ActionPolicyMsg,
) {
    let question = warning(state, rt, automatic_zero_on);
    for control in &mut policy.controls {
        if control.cmd == "StartFill" && control.enabled {
            control.confirm = question.clone();
        }
    }
}

#[cfg(test)]
#[path = "fill_zero/tests.rs"]
mod tests;
