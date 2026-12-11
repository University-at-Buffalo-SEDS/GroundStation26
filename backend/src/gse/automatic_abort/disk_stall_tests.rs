//! Automatic aborts on a disk that has stopped answering, and the order of
//! their records. A stall ends only when the test ends it (or after 30 s), so
//! an ABORT that arrives before that waited for no disk. `WAIT` only bounds a
//! failing run.
use super::*;
use crate::disk_stall::{Site, Stall};
use sedsnet::router::{EndpointHandler, Router, RouterConfig, RouterSideOptions};
use std::sync::mpsc::{Receiver, channel};
use std::time::Duration;

include!("disk_stall_tests/abort_while_stalled.rs");

include!("disk_stall_tests/records_and_claims.rs");

include!("disk_stall_tests/admission_exclusion.rs");
