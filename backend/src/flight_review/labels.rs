//! What a motor & flight review marks SIMULATED, and the words the station
//! sends for it (the frontend renders them as given; it never decides from a
//! mode id).
//!
//! Only an actual simulated data source is SIMULATED: simulated firmware, the
//! internal flight sim or the FlightSim runtime when the data was recorded
//! (a capture provenance other than `hardware`), or a fire archive record that
//! is itself simulated. The integrated ground test's replayed flight (the FC
//! flies recorded flight data: IGT mode, or HITL with the HITL replay) makes
//! the flight section SIMULATED and leaves the stand's motor real. The
//! operating mode by itself never makes anything simulated: HITL, test fire
//! and normal mode all run real hardware.
//!
//! The frontend's offline review holds an exact copy of this file
//! (`scripts/check_review_port.py`): keep it free of crate paths.

/// Whether a capture provenance names a simulated source. `hardware`, and a
/// recording without a provenance, are real.
pub fn provenance_simulated(provenance: Option<&str>) -> bool {
    provenance.is_some_and(|p| p != "hardware")
}

/// The review's simulated flags and the station's notice for them.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Marking {
    /// Any section is simulated.
    pub simulated: bool,
    pub motor: bool,
    pub flight: bool,
    /// Shown above the sections; None when everything is real.
    pub notice: Option<String>,
}

/// `data_simulated`: a simulated data source (see the module text).
/// `replayed_flight`: the FC flies the integrated ground test's replay.
/// `source`: the provenance, for the notice.
pub fn marking(data_simulated: bool, replayed_flight: bool, source: Option<&str>) -> Marking {
    let flight = data_simulated || replayed_flight;
    let notice = if data_simulated {
        let source = source
            .filter(|p| *p != "hardware")
            .map(|p| p.replace('_', " "))
            .unwrap_or_else(|| "simulator".to_owned());
        Some(format!(
            "Simulated data source ({source}): every value here is SIMULATED."
        ))
    } else if replayed_flight {
        Some("Replayed flight: the motor section is the stand's real burn; the flight summary is the FC's SIMULATED replay of recorded flight data.".to_owned())
    } else {
        None
    };
    Marking {
        simulated: flight,
        motor: data_simulated,
        flight,
        notice,
    }
}

/// The operator-facing name of a station mode id (an unknown id as given).
pub fn mode_label(mode: Option<&str>) -> String {
    match mode {
        Some("normal") => "Normal (flight)".to_owned(),
        Some("hitl") => "HITL".to_owned(),
        Some("test_fire") => "Test fire".to_owned(),
        Some("testing") => "Testing".to_owned(),
        Some("integrated_ground_test") => "Integrated ground test".to_owned(),
        Some(other) if !other.is_empty() => other.replace('_', " "),
        _ => "Unknown mode".to_owned(),
    }
}
