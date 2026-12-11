//! Actual HTTP handlers and packed SDK admission. AB GPIO/NVM is independently
//! qualified in firmware; this peer supplies only correlated protocol readback.
use super::*;
use sedsnet::router::{EndpointHandler, Router, RouterConfig, RouterSideOptions};
use std::sync::{
    Condvar, OnceLock,
    atomic::{AtomicU64, Ordering},
};
use tower::ServiceExt;

include!("http_tests/fixture.rs");

include!("http_tests/drive_and_auth.rs");

include!("http_tests/motion_v2.rs");

include!("http_tests/motion_history.rs");

include!("http_tests/interlocks_and_retries.rs");
