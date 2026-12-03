use super::*;
use crate::recording_export::tests::{TestDirectory, export_state};
use crate::recording_store::EventKind;
use crate::sd_download::tests::{MockCard, pump, serve_card};
use crate::sd_download::{sdx, xfer};
use sedsnet::router::RouterConfig;

include!("fc_tests/fixtures_and_landing.rs");

include!("fc_tests/igt_collection.rs");

include!("fc_tests/routes_and_radio_budget.rs");
