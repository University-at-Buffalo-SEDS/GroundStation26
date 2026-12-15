//! The live motor prediction's burn from the provider: computed in its own
//! thread, one run at a time. New conditions cancel a run still going (a
//! FlightForge run is killed) and start one for them, so the live predictor
//! never waits for FlightForge.
use super::BurnQuery;
use crate::burn_report::Predicted;
use serde::Serialize;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex};

/// The newest finished burn.
#[derive(Clone, Debug, Default, Serialize)]
pub struct LiveBurn {
    /// The conditions of the result (fill, tank °C, supercharge, ambient).
    pub key: Option<String>,
    pub predicted: Option<Predicted>,
    /// Why there is no prediction for these conditions.
    pub reason: Option<String>,
    pub computed_ms: Option<i64>,
    /// Whether newer conditions are being computed now.
    pub computing: bool,
}

#[derive(Default)]
struct Runner {
    burn: LiveBurn,
    running: Option<(String, Arc<AtomicBool>)>,
}

/// One live burn slot.
#[derive(Default)]
pub struct Live {
    inner: Arc<Mutex<Runner>>,
}

impl Live {
    /// Asks for the burn of these conditions and returns at once. The same
    /// conditions as the newest result or the run going: nothing happens.
    pub fn request_with(
        &self,
        q: BurnQuery,
        now_ms: i64,
        run: impl FnOnce(&BurnQuery, &AtomicBool) -> Result<Predicted, String> + Send + 'static,
    ) {
        let key = q.key();
        let cancel = Arc::new(AtomicBool::new(false));
        {
            let mut r = self.inner.lock().unwrap();
            let running = r.running.as_ref().map(|x| x.0.as_str());
            if r.burn.key.as_deref() == Some(&key) || running == Some(&key) {
                return;
            }
            if let Some((_, old)) = r.running.replace((key.clone(), cancel.clone())) {
                old.store(true, Ordering::Relaxed);
            }
            r.burn.computing = true;
        }
        let inner = self.inner.clone();
        std::thread::spawn(move || {
            let result = run(&q, &cancel);
            let mut r = inner.lock().unwrap();
            if cancel.load(Ordering::Relaxed) {
                return; // newer conditions replaced this run
            }
            r.running = None;
            r.burn = LiveBurn {
                key: Some(key),
                computed_ms: Some(now_ms),
                computing: false,
                reason: result.as_ref().err().cloned(),
                predicted: result.ok(),
            };
        });
    }

    pub fn latest(&self) -> LiveBurn {
        self.inner.lock().unwrap().burn.clone()
    }
}

static LIVE: LazyLock<Live> = LazyLock::new(Live::default);

/// The station's live burn for these conditions (see [`Live::request_with`]).
pub fn request(q: BurnQuery, now_ms: i64) {
    LIVE.request_with(q, now_ms, |q, cancel| super::predict_cancellable(q, cancel));
}

/// The station's newest live burn.
pub fn latest() -> LiveBurn {
    LIVE.latest()
}
