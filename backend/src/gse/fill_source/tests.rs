//! Start fill with the 1000 kg cell as fill source, by itself.
use super::*;

#[test]
fn start_fill_is_refused_only_with_the_1000_kg_cell() {
    for cmd in [TelemetryCommand::StartFill] {
        assert_eq!(
            start_refusal(FillSource::Kg1000Absolute, &cmd),
            Some(START_REFUSAL)
        );
        assert_eq!(start_refusal(FillSource::Kg50, &cmd), None);
    }
    for cmd in [
        TelemetryCommand::PauseFill,
        TelemetryCommand::CancelFill,
        TelemetryCommand::Abort,
        TelemetryCommand::NitrousClose,
        TelemetryCommand::Nitrous,
    ] {
        assert_eq!(start_refusal(FillSource::Kg1000Absolute, &cmd), None);
    }
}
