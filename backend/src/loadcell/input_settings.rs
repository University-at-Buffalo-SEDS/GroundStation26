//! The DAQ load-cell input settings the app offers as one control each
//! (`GET /api/calibration/inputs`): their names, endpoints and choices come
//! from here, so a new input setting needs no new app build.

use super::*;

/// One choice of an input setting.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct InputChoice {
    /// The value `POST {endpoint}` takes as `input`.
    pub value: &'static str,
    /// The choice as the control lists it.
    pub label: &'static str,
    /// The input's name in status lines ("DAQ confirmed: using P5 differential.").
    pub short_label: &'static str,
    /// One line shown while this choice is selected; empty: none.
    #[serde(skip_serializing_if = "str::is_empty")]
    pub note: &'static str,
}

/// One load-cell input setting with its current selection and the DAQ's report.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct InputSetting {
    /// The settings catalog id (`kg50_input`, `kg1000_input`): the app shows
    /// the control only when the catalog lists it, and reads the saved value
    /// under this key in the `POST {endpoint}` reply.
    pub id: &'static str,
    pub label: &'static str,
    /// `GET` gives `{selected, board_input, board_age_ms, state}`; `POST`
    /// with `{"input": value}` selects (permission `calibration_edit`).
    pub endpoint: &'static str,
    pub choices: Vec<InputChoice>,
    /// One line under the control; empty: none.
    #[serde(skip_serializing_if = "str::is_empty")]
    pub note: &'static str,
    /// `{selected, board_input, board_age_ms, state}` as `GET {endpoint}`.
    pub status: serde_json::Value,
}

const SCAN_NOTE: &str = "Selected input uses the fast load-cell scan with a 250 Hz reporting target. Each input keeps its own calibration.";

/// The input settings with the statuses `kg50` and `kg1000` (the trackers'
/// reports for the current selections).
pub fn input_settings(kg50: serde_json::Value, kg1000: serde_json::Value) -> Vec<InputSetting> {
    vec![
        InputSetting {
            id: "kg50_input",
            label: "50 kg input",
            endpoint: "/api/calibration/kg50_input",
            choices: vec![
                InputChoice {
                    value: "amp2",
                    label: "Normal · AMP2 / P8",
                    short_label: "AMP2 / P8",
                    note: "",
                },
                InputChoice {
                    value: "p6_differential",
                    label: "P6 · pin 3 (+) − pin 4 (−)",
                    short_label: "P6 differential",
                    note: "P6 raw readings are differential volts. Calibrate this input on the Calibration page before using kilograms. SD records retain differential ADC samples in volts.",
                },
            ],
            note: SCAN_NOTE,
            status: kg50,
        },
        InputSetting {
            id: "kg1000_input",
            label: "1000 kg input",
            endpoint: "/api/calibration/kg1000_input",
            choices: vec![
                InputChoice {
                    value: "amp1",
                    label: "AMP1 · CH0 amplifier / P7",
                    short_label: "AMP1 / P7",
                    note: "",
                },
                InputChoice {
                    value: "p5_differential",
                    label: "P5 · pin 3 (+) − pin 4 (−)",
                    short_label: "P5 differential",
                    note: "P5 raw readings are differential volts. Calibrate this input on the Calibration page before using kilograms. SD records retain differential ADC samples in volts.",
                },
            ],
            note: SCAN_NOTE,
            status: kg1000,
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_choice_is_a_value_the_endpoint_takes() {
        let settings = input_settings(serde_json::Value::Null, serde_json::Value::Null);
        let ids: Vec<_> = settings.iter().map(|s| s.id).collect();
        assert_eq!(ids, ["kg50_input", "kg1000_input"]);
        for choice in &settings[0].choices {
            let parsed: Kg50Input =
                serde_json::from_value(serde_json::json!(choice.value)).unwrap();
            assert_eq!(serde_json::to_value(parsed).unwrap(), choice.value);
        }
        for choice in &settings[1].choices {
            let parsed: Kg1000Input =
                serde_json::from_value(serde_json::json!(choice.value)).unwrap();
            assert_eq!(serde_json::to_value(parsed).unwrap(), choice.value);
        }
        let json = serde_json::to_value(&settings[1]).unwrap();
        assert_eq!(json["endpoint"], "/api/calibration/kg1000_input");
        assert_eq!(json["choices"][1]["short_label"], "P5 differential");
        assert!(json["choices"][0].get("note").is_none());
    }
}
