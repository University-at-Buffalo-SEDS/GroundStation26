//! The status routes pushed over `/ws`. Each entry reuses the body its HTTP
//! route serves and that route's own permission check; periods bound how
//! late a change can be (safety status: 200 ms or less, under the UI's
//! former 500 ms poll) and how much sampling costs on the Pi.
//!
//! Not pushed: `/api/board-recovery/status`, whose body binds a hash of the
//! caller's own Authorization header, and query-parameter routes such as
//! `/api/recovery_search?device_id=`; those stay polled while their panel is
//! open.

use super::{Resource, Sample, SampleFuture, Sampler};
use crate::auth::{AuthPrincipal, Permission::ViewData};
use crate::state::AppState;
use std::sync::Arc;
use std::time::Duration;

const fn ms(value: u64) -> Duration {
    Duration::from_millis(value)
}

fn gse_status(state: Arc<AppState>) -> SampleFuture {
    Box::pin(async move {
        match crate::gse::status_value(&state) {
            Some(body) => Sample::ok(body),
            None => Sample::error(
                503,
                "Fresh primary GSE observations are unavailable; valve states are unknown.",
            ),
        }
    })
}
fn station_mode(_: Arc<AppState>) -> SampleFuture {
    Box::pin(async move { Sample::ok(crate::station_mode::snapshot()) })
}
fn station_modes(state: Arc<AppState>, principal: AuthPrincipal) -> SampleFuture {
    Box::pin(async move { Sample::ok(crate::station_mode_switch::status_for(&state, &principal)) })
}
fn recovery(state: Arc<AppState>) -> SampleFuture {
    Box::pin(async move { Sample::of(crate::launch_history::api::status_response(&state)).await })
}
fn radio_reject_test(state: Arc<AppState>, principal: AuthPrincipal) -> SampleFuture {
    Box::pin(async move { Sample::ok(crate::radio_reject_test::status_for(&principal, &state)) })
}
fn rrls_status(_: Arc<AppState>) -> SampleFuture {
    Box::pin(async move { Sample::ok(crate::rrls::status()) })
}
fn rrls_control(_: Arc<AppState>) -> SampleFuture {
    Box::pin(async move { Sample::ok(crate::command_proxy::status()) })
}
fn radio_modem(_: Arc<AppState>) -> SampleFuture {
    Box::pin(async move { Sample::ok(crate::comms::rfd_modem::status()) })
}
fn radio_link_stats(_: Arc<AppState>) -> SampleFuture {
    Box::pin(async move { Sample::ok(crate::comms::radio_link_stats::status()) })
}
fn board_config(state: Arc<AppState>) -> SampleFuture {
    Box::pin(async move { Sample::ok(crate::board_config_sync::view(&state)) })
}
fn antenna(_: Arc<AppState>) -> SampleFuture {
    Box::pin(async move { Sample::ok(crate::antenna::snapshot()) })
}
fn igt(state: Arc<AppState>) -> SampleFuture {
    Box::pin(async move { Sample::ok(state.igt.status()) })
}
fn proximity(state: Arc<AppState>) -> SampleFuture {
    Box::pin(async move { Sample::ok(crate::proximity_lock::status(&state)) })
}
fn flight_phases(state: Arc<AppState>) -> SampleFuture {
    Box::pin(async move { Sample::ok(crate::flight_phases::live(&state)) })
}
fn firmware_sim(_: Arc<AppState>) -> SampleFuture {
    Box::pin(async move { Sample::ok(crate::firmware_sim_mode::status_json()) })
}
fn live_prediction(state: Arc<AppState>) -> SampleFuture {
    Box::pin(async move { Sample::ok(crate::live_prediction::view(&state)) })
}
fn searched_area(state: Arc<AppState>) -> SampleFuture {
    Box::pin(async move { Sample::ok(crate::recovery_search::pushed_searched_area(state).await) })
}
fn sim_progress(_: Arc<AppState>) -> SampleFuture {
    Box::pin(async move { Sample::ok(crate::sim_progress::snapshot()) })
}
fn los_prediction(state: Arc<AppState>) -> SampleFuture {
    Box::pin(async move { Sample::ok(crate::los_predict::view(&state)) })
}

pub static RESOURCES: &[Resource] = &[
    // Simulation progress: a running simulation and the Simulator's list
    // changes (finished runs, new recordings, refines), without polling.
    Resource {
        path: crate::sim_progress::PATH,
        permission: ViewData,
        period: ms(250),
        sampler: Sampler::Shared(sim_progress),
    },
    // Safety-relevant: GSE valves/phase/interlocks and the operating mode.
    Resource {
        path: "/api/gse/status",
        permission: ViewData,
        period: ms(200),
        sampler: Sampler::Shared(gse_status),
    },
    Resource {
        path: "/api/station_mode",
        permission: ViewData,
        period: ms(250),
        sampler: Sampler::Shared(station_mode),
    },
    Resource {
        path: "/api/station-modes",
        permission: ViewData,
        period: ms(500),
        sampler: Sampler::Personal(station_modes),
    },
    Resource {
        path: "/api/rrls/control",
        permission: ViewData,
        period: ms(250),
        sampler: Sampler::Shared(rrls_control),
    },
    Resource {
        path: "/api/recovery",
        permission: ViewData,
        period: ms(250),
        sampler: Sampler::Shared(recovery),
    },
    Resource {
        path: "/api/radio/reject-test",
        permission: ViewData,
        period: ms(500),
        sampler: Sampler::Personal(radio_reject_test),
    },
    Resource {
        path: "/api/rrls/status",
        permission: ViewData,
        period: ms(500),
        sampler: Sampler::Shared(rrls_status),
    },
    Resource {
        path: "/api/igt",
        permission: ViewData,
        period: ms(500),
        sampler: Sampler::Shared(igt),
    },
    Resource {
        path: "/api/proximity",
        permission: ViewData,
        period: ms(1000),
        sampler: Sampler::Shared(proximity),
    },
    Resource {
        path: "/api/board-config/status",
        permission: ViewData,
        period: ms(1000),
        sampler: Sampler::Shared(board_config),
    },
    Resource {
        path: "/api/radio/modem",
        permission: ViewData,
        period: ms(1000),
        sampler: Sampler::Shared(radio_modem),
    },
    Resource {
        path: "/api/radio/link_stats",
        permission: ViewData,
        period: ms(1000),
        sampler: Sampler::Shared(radio_link_stats),
    },
    Resource {
        path: "/api/antenna/status",
        permission: ViewData,
        period: ms(1000),
        sampler: Sampler::Shared(antenna),
    },
    Resource {
        path: "/api/flight_phases",
        permission: ViewData,
        period: ms(1000),
        sampler: Sampler::Shared(flight_phases),
    },
    Resource {
        path: "/api/firmware-sim",
        permission: ViewData,
        period: ms(1000),
        sampler: Sampler::Shared(firmware_sim),
    },
    Resource {
        path: "/api/live_prediction",
        permission: ViewData,
        period: ms(1000),
        sampler: Sampler::Shared(live_prediction),
    },
    Resource {
        path: "/api/los_prediction",
        permission: ViewData,
        period: ms(1000),
        sampler: Sampler::Shared(los_prediction),
    },
    // The recovery search's shared searched area (display only).
    Resource {
        path: crate::recovery_search::SEARCHED_AREA_PATH,
        permission: ViewData,
        period: ms(1000),
        sampler: Sampler::Shared(searched_area),
    },
];
