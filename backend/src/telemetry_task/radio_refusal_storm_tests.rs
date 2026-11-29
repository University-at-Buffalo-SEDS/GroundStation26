//! A modeled RFD uplink: the station's own router and radio budget, a slow
//! paced writer and a Flight Computer router on the far end, all in one
//! virtual clock. Used to measure refusal churn, receipt/time-sync delivery
//! and large-frame progress on the busy radio.
use super::*;
use sedsnet::config::DataType;
use sedsnet::router::{EndpointHandler, RouterConfig, RouterSideOptions};
use sedsnet::timesync::{TimeSyncConfig, TimeSyncRole};
use std::sync::atomic::AtomicU64;

include!("radio_refusal_storm_tests/uplink_saturation.rs");

include!("radio_refusal_storm_tests/latency_and_cadence.rs");

include!("radio_refusal_storm_tests/queue_order.rs");
