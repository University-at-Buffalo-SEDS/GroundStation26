//! What each station mode means to a client, served with the mode
//! (`/api/station_mode` `mode_profile`, `/api/station-modes` `modes[].profile`
//! and `options[].switch_note`). The UI decides presentation from these
//! properties and never from the mode id, so a mode added here needs no UI
//! change. Presentation only: nothing here enables, gates or sends a command;
//! the station enforces every rule itself. docs/backend/station-modes.md.
use super::Mode;
use crate::sequences::ControlSection;
use serde::Serialize;

/// One Actions-tab section after Safety (which always leads and never
/// collapses), with its operator label and whether it starts open.
#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
pub struct SectionDefault {
    pub section: ControlSection,
    pub label: &'static str,
    pub open: bool,
}

/// The operator label of one Actions-tab section, by its stable id.
#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
pub struct SectionLabel {
    pub section: &'static str,
    pub label: &'static str,
}

/// Every section a client may show, Safety and the client-side Other
/// included, with its label ([`ControlSection::label`]).
pub fn section_labels() -> Vec<SectionLabel> {
    ControlSection::ALL
        .iter()
        .map(|s| SectionLabel {
            section: s.id(),
            label: s.label(),
        })
        .chain(std::iter::once(SectionLabel {
            section: crate::sequences::OTHER_SECTION_ID,
            label: crate::sequences::OTHER_SECTION_LABEL,
        }))
        .collect()
}

/// Where the integrated-ground-test presentation (the Ground test section and
/// its controls, the SIMULATED FLIGHT DATA banner, the stand panels) applies.
#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum GroundTest {
    /// Always: the Ground test section leads, even with no control in it.
    Always,
    /// Only while the station reports the ground-test replay on
    /// (`/api/igt` `igt_active`): the section leads open then, and is listed
    /// last and closed, without its commands, otherwise.
    WithReplay,
    /// Never: the section and the presentation are not shown.
    Never,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct Profile {
    /// The operator-facing mode name.
    pub label: &'static str,
    /// Actions-tab section order and default open state after Safety. A
    /// section holding a control that is not listed is appended open, except
    /// Ground test, which follows `ground_test`.
    pub action_sections: Vec<SectionDefault>,
    /// The label of every section a client may show (Safety, Ground test
    /// and Other included, whether or not this mode lists them).
    pub section_labels: Vec<SectionLabel>,
    pub ground_test: GroundTest,
    /// The `/api/igt/settings` toggles this mode offers (`mock_wet_dress`,
    /// `hitl_replay`).
    pub ground_test_settings: Vec<&'static str>,
    /// The primary enforces the operator bench interlocks (button, launch,
    /// safety, physical-launch source) and keeps their retained configuration.
    pub primary_interlocks: bool,
    /// Shown in the review before switching into this mode.
    pub switch_note: Option<&'static str>,
}

const IGT_SWITCH_NOTE: &str = "Integrated ground test: a real fill and motor fire on the stand while the FC flies a simulated flight (a recorded one, or the stand's thrust). Every view shows a red SIMULATED FLIGHT DATA banner; the recovery pyros fire at the deployment events (an administrator types LIVE PYRO to enter the ground test).";

pub fn label(mode: Mode) -> &'static str {
    match mode {
        Mode::Normal => "Normal",
        Mode::Hitl => "HITL",
        Mode::TestFire => "Test fire",
        Mode::Testing => "Testing",
        Mode::IntegratedGroundTest => "Integrated ground test",
    }
}

fn sections(mode: Mode) -> Vec<SectionDefault> {
    use ControlSection::*;
    let list: &[(ControlSection, bool)] = match mode {
        // Flight: launch path first, then the FC, then the fill system.
        Mode::Normal => &[
            (Sequences, true),
            (FlightComputer, true),
            (FillSystem, true),
            (AvBay, true),
            (Recovery, true),
            (Testing, false),
        ],
        // Test fire has no flight computer: FC and AV bay go last, closed.
        Mode::TestFire => &[
            (Sequences, true),
            (FillSystem, true),
            (Recovery, true),
            (FlightComputer, false),
            (AvBay, false),
            (Testing, false),
        ],
        // HITL bench: everything, open, grouped.
        Mode::Hitl => &[
            (Sequences, true),
            (FillSystem, true),
            (FlightComputer, true),
            (AvBay, true),
            (Recovery, true),
            (Testing, true),
        ],
        // Integrated ground test: the ground-test controls lead, then the
        // fill/fire path as in a test fire, then the AV bay as in flight.
        Mode::IntegratedGroundTest => &[
            (GroundTest, true),
            (Sequences, true),
            (FillSystem, true),
            (FlightComputer, true),
            (AvBay, true),
            (Recovery, true),
            (Testing, false),
        ],
        // Simulator: the simulator controls lead.
        Mode::Testing => &[
            (Testing, true),
            (Sequences, true),
            (FlightComputer, true),
            (FillSystem, true),
            (AvBay, true),
            (Recovery, true),
        ],
    };
    list.iter()
        .map(|&(section, open)| SectionDefault {
            section,
            label: section.label(),
            open,
        })
        .collect()
}

pub fn profile(mode: Mode) -> Profile {
    let (ground_test, ground_test_settings) = match mode {
        Mode::IntegratedGroundTest => (GroundTest::Always, vec!["mock_wet_dress"]),
        Mode::Hitl => (GroundTest::WithReplay, vec!["hitl_replay"]),
        Mode::Normal | Mode::TestFire | Mode::Testing => (GroundTest::Never, Vec::new()),
    };
    Profile {
        label: label(mode),
        action_sections: sections(mode),
        section_labels: section_labels(),
        ground_test,
        ground_test_settings,
        primary_interlocks: mode == Mode::Hitl,
        switch_note: (mode == Mode::IntegratedGroundTest).then_some(IGT_SWITCH_NOTE),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const ALL: [Mode; 5] = [
        Mode::Normal,
        Mode::Hitl,
        Mode::TestFire,
        Mode::Testing,
        Mode::IntegratedGroundTest,
    ];

    #[test]
    fn every_mode_lists_each_section_once_and_never_safety() {
        for mode in ALL {
            let p = profile(mode);
            let mut seen = std::collections::BTreeSet::new();
            for s in &p.action_sections {
                assert!(seen.insert(s.section), "{mode:?} repeats {:?}", s.section);
                assert_ne!(s.section, ControlSection::Safety, "Safety always leads");
            }
            // Ground test is listed exactly where the mode always shows it.
            assert_eq!(
                seen.contains(&ControlSection::GroundTest),
                p.ground_test == GroundTest::Always,
                "{mode:?}"
            );
            assert_eq!(
                p.ground_test_settings.is_empty(),
                p.ground_test == GroundTest::Never
            );
        }
    }

    #[test]
    fn section_ids_are_the_serialized_names_and_labels_are_the_decided_ones() {
        for s in ControlSection::ALL {
            assert_eq!(serde_json::to_value(s).unwrap(), s.id());
        }
        let labels: Vec<(&str, &str)> = section_labels()
            .iter()
            .map(|l| (l.section, l.label))
            .collect();
        assert_eq!(
            labels,
            [
                ("safety", "Safety / Abort"),
                ("ground_test", "Ground test"),
                ("fill_system", "Fill system"),
                ("sequences", "Launch"),
                ("flight_computer", "FC"),
                ("av_bay", "AV bay"),
                ("recovery", "Recovery"),
                ("testing", "Testing"),
                ("other", "Other"),
            ]
        );
    }

    #[test]
    fn serves_the_documented_shape() {
        let v = serde_json::to_value(profile(Mode::Hitl)).unwrap();
        assert_eq!(v["label"], "HITL");
        assert_eq!(v["ground_test"], "with_replay");
        assert_eq!(
            v["ground_test_settings"],
            serde_json::json!(["hitl_replay"])
        );
        assert_eq!(v["primary_interlocks"], true);
        assert_eq!(v["switch_note"], serde_json::Value::Null);
        assert_eq!(
            v["action_sections"][0],
            serde_json::json!({"section": "sequences", "label": "Launch", "open": true})
        );
        assert_eq!(
            v["section_labels"][0],
            serde_json::json!({"section": "safety", "label": "Safety / Abort"})
        );
        assert_eq!(
            v["section_labels"].as_array().unwrap().last().unwrap(),
            &serde_json::json!({"section": "other", "label": "Other"})
        );
        let igt = serde_json::to_value(profile(Mode::IntegratedGroundTest)).unwrap();
        assert_eq!(igt["ground_test"], "always");
        assert!(igt["switch_note"].as_str().unwrap().contains("LIVE PYRO"));
    }
}
