//! `flight-predict --inputs inputs.json [--model model.json] [--out result.json]`
//!
//! Runs one prediction with the station's model outside the station
//! (docs/flight-predictor.md). Without `--model` it flies the committed
//! reference vehicle and fire; without `--out` it prints the result.
use flight_predictor::predict::{self, Inputs, Model};
use std::process::ExitCode;

fn read<T: serde::de::DeserializeOwned>(path: &str, what: &str) -> Result<T, String> {
    let text =
        std::fs::read_to_string(path).map_err(|e| format!("cannot read {what} {path}: {e}"))?;
    serde_json::from_str(&text).map_err(|e| format!("{what} {path} is not valid: {e}"))
}

fn main() -> ExitCode {
    let mut args = std::env::args().skip(1);
    let (mut inputs, mut model, mut out) = (None, None, None);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--inputs" => inputs = args.next(),
            "--model" => model = args.next(),
            "--out" => out = args.next(),
            "-h" | "--help" => {
                println!(
                    "usage: flight-predict --inputs inputs.json [--model model.json] [--out result.json]"
                );
                return ExitCode::SUCCESS;
            }
            other => {
                eprintln!("unknown argument {other}; see --help");
                return ExitCode::from(2);
            }
        }
    }
    let Some(inputs_path) = inputs else {
        eprintln!("--inputs is required; see --help");
        return ExitCode::from(2);
    };
    let result = (|| -> Result<String, String> {
        let inputs: Inputs = read(&inputs_path, "inputs")?;
        let model: Model = match &model {
            Some(path) => read(path, "model")?,
            None => Model::default(),
        };
        let output = predict::run(&model, &inputs)?;
        serde_json::to_string_pretty(&output).map_err(|e| e.to_string())
    })();
    match result {
        Ok(text) => {
            if let Some(path) = out {
                if let Err(e) = std::fs::write(&path, text + "\n") {
                    eprintln!("cannot write {path}: {e}");
                    return ExitCode::FAILURE;
                }
            } else {
                println!("{text}");
            }
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    }
}
