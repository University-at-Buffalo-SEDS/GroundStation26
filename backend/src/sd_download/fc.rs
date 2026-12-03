//! Automatic collection of the Flight Computer's SD launch file after landing.
//!
//! No operator action: when the FC's own state report says Landed and holds
//! it for [`LANDED_CONFIRM_MS`] (a transient Landed that reverts does not
//! count), or the FC reports Recovery, a job is queued in
//! `data/sd-downloads/FC/jobs.json`. The worker then, over SEDSnet P2P port
//! 4511 (SD transfer protocol v2 as the DAQ, FC directory 0 = card root):
//!
//! 1. lists the card root and picks the newest `irec_LAUNCH*` file of this
//!    flight ([`choose_launch_file`]);
//! 2. downloads it into `sd-downloads/FC/ROOT/<name>.part` (resumable by
//!    offset across link drops and station restarts);
//! 3. in integrated ground test, records which `/IGT` replay dataset was on
//!    the card (FC directory 1: names, sizes and the FC's SHA-256, matched
//!    against `test-data/igt`; nothing else is downloaded);
//! 4. attaches it to the matching launch, HITL or ground-test capture
//!    (`board_sd/FC/<name>`, provenance `network_download` + link, plus the
//!    IGT dataset), notifies the operator and queues the burn-report
//!    recompute;
//! 5. optionally (admin setting `fc_sd_leadup`, default on) reads the 60 s
//!    lead-up window from the same boot's ordinary file (`leadup.rs`).
//!
//! Flight and ground-test images both serve the SD read service; an FC whose
//! BOARD_HEALTH reports none (word 6 bit 29 clear) gets one bounded listing
//! and then a clear "not available" notice instead of endless retries.
//!
//! It is the lowest-priority user of the link: a streamed transfer whose
//! window and rate the station sets ([`profile`], [`rate`]: radio 460-byte
//! DATA messages, window 6, 768 B/s of DATA rising to 1280 B/s while the
//! link is calm; wired 512-byte messages, window 8, 64 KiB/s), paused (rate 0)
//! while commands
//! were sent in the last 10 s, while recovery GPS stalls, while the radio is
//! congested or poor, while another SD transfer or the DAQ launch fetch runs,
//! and while an operator stop is in force (persisted). Failures back off up
//! to 60 s and are retried until the job completes; nothing gives up after a
//! deadline.
use super::*;
use crate::recording_store::board_sd::{self, IgtDatasetProvenance};
use std::collections::{HashSet, VecDeque};

#[cfg(test)]
#[path = "fc_tests.rs"]
mod tests;

#[path = "fc/links_and_signals.rs"]
mod links_and_signals;
#[path = "fc/status_routes.rs"]
mod status_routes;
#[path = "fc/worker_steps.rs"]
mod worker_steps;
pub use links_and_signals::*;
pub use status_routes::*;
pub(crate) use worker_steps::*;
// Explicit: `super::*` also brings the download jobs' `status` route.
pub(crate) use status_routes::status;
