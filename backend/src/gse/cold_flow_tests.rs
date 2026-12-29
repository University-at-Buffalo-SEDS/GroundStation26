//! Actual routes, physical-edge sender, public SDK controller packet path and
//! source engine tick. Disposable memory endpoints only: no GPIO/serial/service.
use super::*;
use axum::{
    body::{Body, to_bytes},
    http::Request as HttpRequest,
};
use gse_sequence::{CLOSED, RELIEVED};
use tower::ServiceExt;

include!("cold_flow_tests/fixture_and_routes.rs");

include!("cold_flow_tests/held_core.rs");

include!("cold_flow_tests/preparation_and_pause.rs");

include!("cold_flow_tests/sequence_and_nitrogen_hold.rs");

include!("cold_flow_tests/pressurise_refusals.rs");

include!("cold_flow_tests/launch_lock.rs");
