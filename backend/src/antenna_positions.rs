//! Administrator-saved station positions. Static fallbacks never create a GPS lock.
//!
//! Besides the two stations: the pad (the proximity lock's geofence centre;
//! nothing else reads it) and a manual rocket position with its mode, used
//! for the displayed rocket position only (antenna aiming, link prediction,
//! the map and watch) when there is no rocket GPS fix. Neither feeds flight
//! logic: the launch GPS-lock check reads the live rocket fix alone.
use super::{AltitudeReference, Fix};
use crate::{
    auth::{Permission, StreamRole},
    state::AppState,
};
use axum::{
    Json,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock},
};
const MAX_BYTES: u64 = 16 * 1024;
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    #[default]
    Manual,
    /// The location of the operator's phone or computer.
    DeviceLocation,
    /// Copied from the station's own live GPS fix in the editor.
    StationGps,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Coordinate {
    pub latitude: f64,
    pub longitude: f64,
    #[serde(default)]
    pub altitude_m: Option<f64>,
    #[serde(default)]
    pub accuracy_m: Option<f64>,
    #[serde(default)]
    pub source: Source,
}
impl Coordinate {
    fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            crate::geo_valid::valid_lat_lon(self.latitude, self.longitude)
                && self
                    .altitude_m
                    .is_none_or(|v| v.is_finite() && (-15_000.0..=100_000.0).contains(&v))
                && self.accuracy_m.is_none_or(|v| v.is_finite() && v >= 0.0),
            "Invalid station coordinate"
        );
        Ok(())
    }
    fn fix(&self, station: &str) -> Fix {
        Fix {
            latitude: self.latitude,
            longitude: self.longitude,
            altitude_m: self.altitude_m,
            altitude_reference: AltitudeReference::Unknown,
            accuracy_m: self.accuracy_m,
            geoid_separation_m: None,
            age_ms: 0,
            stale: false,
            manual: true,
            source: format!(
                "Saved {station} ({})",
                match self.source {
                    Source::Manual => "manual",
                    Source::DeviceLocation => "device location",
                    Source::StationGps => "station GPS",
                }
            ),
        }
    }
}
/// Which rocket position is served: the live GPS fix, the manual position,
/// or the GPS fix with the manual position as the fallback (the default).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RocketMode {
    /// Live GPS while it has a fresh fix; else the manual position; else the
    /// stale fix.
    #[default]
    Auto,
    /// The manual position only (none while it is unset).
    Manual,
    /// The live fix only, as before manual positions existed.
    Gps,
}
fn is_default_mode(mode: &RocketMode) -> bool {
    *mode == RocketMode::Auto
}
/// Saved configuration only: no live GPS, local revision, clock or editor.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SavedPositions {
    pub ground_station: Option<Coordinate>,
    pub rrls: Option<Coordinate>,
    /// The pad: the proximity lock's geofence centre.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pad: Option<Coordinate>,
    /// The manual rocket position (see [`RocketMode`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rocket: Option<Coordinate>,
    #[serde(default, skip_serializing_if = "is_default_mode")]
    pub rocket_mode: RocketMode,
}
impl SavedPositions {
    pub fn validate(&self) -> anyhow::Result<()> {
        for position in [&self.ground_station, &self.rrls, &self.pad, &self.rocket]
            .into_iter()
            .flatten()
        {
            position.validate()?;
        }
        Ok(())
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Document {
    pub version: u8,
    pub revision: u64,
    pub ground_station: Option<Coordinate>,
    pub rrls: Option<Coordinate>,
    /// The pad: the proximity lock's geofence centre. Absent in files from
    /// before it existed (the lock then warns that no pad is set; the rocket
    /// position is never copied in).
    #[serde(default)]
    pub pad: Option<Coordinate>,
    /// The manual rocket position.
    #[serde(default)]
    pub rocket: Option<Coordinate>,
    #[serde(default)]
    pub rocket_mode: RocketMode,
    pub updated_at_ms: Option<i64>,
    pub updated_by: Option<String>,
}
impl Default for Document {
    fn default() -> Self {
        Self {
            version: 1,
            revision: 0,
            ground_station: None,
            rrls: None,
            pad: None,
            rocket: None,
            rocket_mode: RocketMode::Auto,
            updated_at_ms: None,
            updated_by: None,
        }
    }
}
impl Document {
    fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(self.version == 1, "Unsupported station position file");
        for p in [&self.ground_station, &self.rrls, &self.pad, &self.rocket]
            .into_iter()
            .flatten()
        {
            p.validate()?;
        }
        anyhow::ensure!(
            self.updated_by.as_ref().is_none_or(|v| v.len() <= 192),
            "Invalid position editor"
        );
        Ok(())
    }
}
struct Store {
    path: PathBuf,
    document: Document,
}
impl Store {
    fn snapshot(&self) -> SavedPositions {
        SavedPositions {
            ground_station: self.document.ground_station.clone(),
            rrls: self.document.rrls.clone(),
            pad: self.document.pad.clone(),
            rocket: self.document.rocket.clone(),
            rocket_mode: self.document.rocket_mode,
        }
    }
    fn compare_and_save(
        &mut self,
        expected: &SavedPositions,
        next: SavedPositions,
    ) -> anyhow::Result<()> {
        next.validate()?;
        anyhow::ensure!(
            self.snapshot() == *expected,
            "Saved station positions changed locally"
        );
        self.save(
            Update {
                expected_revision: self.document.revision,
                ground_station: next.ground_station,
                rrls: next.rrls,
                pad: next.pad,
                rocket: next.rocket,
                rocket_mode: next.rocket_mode,
                launch_site: None,
            },
            "paired station",
        )?;
        Ok(())
    }
    fn open(path: PathBuf) -> anyhow::Result<Self> {
        let document = match fs::File::open(&path) {
            Ok(file) => {
                anyhow::ensure!(
                    file.metadata()?.len() <= MAX_BYTES,
                    "Station position file too large"
                );
                let mut bytes = Vec::new();
                file.take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
                anyhow::ensure!(
                    bytes.len() as u64 <= MAX_BYTES,
                    "Station position file too large"
                );
                serde_json::from_slice(&bytes)?
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Document::default(),
            Err(e) => return Err(e.into()),
        };
        let mut document: Document = document;
        // A position saved as (0, 0) before that point counted as no fix is
        // no saved position, not a reason to refuse the whole file.
        for slot in [
            &mut document.ground_station,
            &mut document.rrls,
            &mut document.pad,
            &mut document.rocket,
        ] {
            if slot
                .as_ref()
                .is_some_and(|p| !crate::geo_valid::valid_lat_lon(p.latitude, p.longitude))
            {
                *slot = None;
            }
        }
        let value = Self { path, document };
        value.document.validate()?;
        Ok(value)
    }
    fn save(&mut self, request: Update, editor: &str) -> anyhow::Result<Document> {
        anyhow::ensure!(
            request.expected_revision == self.document.revision,
            "Positions changed elsewhere; reload before saving"
        );
        let revision = self
            .document
            .revision
            .checked_add(1)
            .ok_or_else(|| anyhow::anyhow!("Position revision exhausted"))?;
        let next = Document {
            version: 1,
            revision,
            ground_station: request.ground_station,
            rrls: request.rrls,
            pad: request.pad,
            rocket: request.rocket,
            rocket_mode: request.rocket_mode,
            updated_at_ms: Some(
                (time::OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000) as i64,
            ),
            updated_by: Some(editor.into()),
        };
        next.validate()?;
        let bytes = serde_json::to_vec_pretty(&next)?;
        anyhow::ensure!(
            bytes.len() as u64 <= MAX_BYTES,
            "Station position file too large"
        );
        let parent = self
            .path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        fs::create_dir_all(parent)?;
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_nanos();
        let temporary = self
            .path
            .with_extension(format!("{}.{nonce}.tmp", std::process::id()));
        let result = (|| -> anyhow::Result<()> {
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&temporary)?;
            file.write_all(&bytes)?;
            file.sync_all()?;
            fs::rename(&temporary, &self.path)?;
            Ok(())
        })();
        if result.is_err() {
            let _ = fs::remove_file(&temporary);
        }
        result?;
        self.document = next;
        Ok(self.document.clone())
    }
}
/// `POST /api/station_positions`: the whole document (every row), so an
/// omitted row is cleared.
#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Update {
    pub expected_revision: u64,
    pub ground_station: Option<Coordinate>,
    pub rrls: Option<Coordinate>,
    #[serde(default)]
    pub pad: Option<Coordinate>,
    #[serde(default)]
    pub rocket: Option<Coordinate>,
    #[serde(default)]
    pub rocket_mode: RocketMode,
    /// The FC launch site, edited in the same Station locations form:
    /// absent leaves it unchanged, `null` resets it to the FC's compiled
    /// default, `{lat_deg, lon_deg, alt_msl_m}` sets it. Not part of the
    /// saved file or the paired-station document; it is the setting behind
    /// `/api/fc/launch-site` (administrator, primary station only).
    #[serde(default, deserialize_with = "present")]
    pub launch_site: Option<Option<crate::launch_site::Site>>,
}
/// A present field, even `null`, is `Some`; an absent one stays `None`.
fn present<'de, D, T>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}
/// The served document: the saved file plus the configured FC launch site
/// (`null` while the FC uses its compiled default) and whether this station
/// takes one (`launch_site_supported`: the primary, not the RRLS).
fn served(state: &AppState, document: &Document) -> serde_json::Value {
    let mut value = serde_json::to_value(document).unwrap_or_default();
    if let Some(map) = value.as_object_mut() {
        map.insert(
            "launch_site".into(),
            serde_json::to_value(crate::launch_site::configured(state)).unwrap_or_default(),
        );
        // The FC launch site is set at the primary station only.
        map.insert(
            "launch_site_supported".into(),
            serde_json::Value::Bool(!crate::rrls::is_rrls()),
        );
    }
    value
}
static STORE: OnceLock<Mutex<Option<Store>>> = OnceLock::new();
fn store() -> &'static Mutex<Option<Store>> {
    STORE.get_or_init(|| {
        let path = std::env::var_os("GS_STATION_POSITIONS_PATH")
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("config/station_positions.json")
            });
        Mutex::new(match Store::open(path) {
            Ok(store) => Some(store),
            Err(e) => {
                log::warn!("Cannot load saved station positions: {e}");
                None
            }
        })
    })
}
pub fn saved_snapshot() -> anyhow::Result<SavedPositions> {
    store()
        .lock()
        .unwrap()
        .as_ref()
        .map(Store::snapshot)
        .ok_or_else(|| anyhow::anyhow!("Cannot load saved station positions"))
}
/// The content comparison and durable write share one lock with administrator
/// edits. A concurrent local edit remains intact and must be resolved explicitly.
pub fn compare_and_save(expected: &SavedPositions, next: SavedPositions) -> anyhow::Result<()> {
    store()
        .lock()
        .unwrap()
        .as_mut()
        .ok_or_else(|| anyhow::anyhow!("Cannot load saved station positions"))?
        .compare_and_save(expected, next)
}
/// The saved pad position, if any (the proximity lock's geofence centre).
pub fn saved_pad() -> Option<Coordinate> {
    store().lock().unwrap().as_ref()?.document.pad.clone()
}
/// The pad as a position for the map (static, `manual`).
pub fn pad_fix() -> Option<Fix> {
    saved_pad().map(|p| p.fix("Pad"))
}
/// The manual rocket position and the mode that decides when it is served.
pub fn rocket_manual() -> (Option<Fix>, RocketMode) {
    let store = store().lock().unwrap();
    let Some(store) = store.as_ref() else {
        return (None, RocketMode::Auto);
    };
    (
        store.document.rocket.as_ref().map(|p| p.fix("rocket")),
        store.document.rocket_mode,
    )
}
pub fn fallbacks() -> (Option<Fix>, Option<Fix>) {
    let store = store().lock().unwrap();
    let Some(store) = store.as_ref() else {
        return (None, None);
    };
    (
        store
            .document
            .ground_station
            .as_ref()
            .map(|p| p.fix("GroundStation")),
        store.document.rrls.as_ref().map(|p| p.fix("RRLS")),
    )
}
pub async fn get(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(e) = crate::web::authorize_headers(&state, &headers, Permission::ViewData).await {
        return e;
    }
    let document = store().lock().unwrap().as_ref().map(|s| s.document.clone());
    match document {
        Some(document) => Json(served(&state, &document)).into_response(),
        None => (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Cannot load saved station positions",
        )
            .into_response(),
    }
}
pub async fn set(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(request): Json<Update>,
) -> Response {
    let principal =
        match crate::web::authorize_headers(&state, &headers, Permission::ViewData).await {
            Ok(p) => p,
            Err(e) => return e,
        };
    if principal.anonymous || !principal.roles.contains(&StreamRole::Admin) {
        return (StatusCode::FORBIDDEN, "Application administrator required").into_response();
    }
    // A launch site change is checked before anything is saved, so a refused
    // site never leaves the positions half applied.
    let launch_site = request
        .launch_site
        .filter(|site| crate::launch_site::changes(&state, site.as_ref()));
    if let Some(site) = &launch_site {
        if let Err((status, error)) = crate::launch_site::authorize(&principal)
            .and_then(|()| site.as_ref().map_or(Ok(()), crate::launch_site::check))
        {
            return (status, error).into_response();
        }
    }
    let editor = principal
        .username
        .clone()
        .unwrap_or_else(|| "administrator".into());
    let shared = state.clone();
    match tokio::task::spawn_blocking(move || {
        let document = {
            let mut guard = store().lock().unwrap();
            let s = guard
                .as_mut()
                .ok_or_else(|| anyhow::anyhow!("Cannot load saved station positions"))?;
            if request.expected_revision != s.document.revision {
                return Ok::<_, anyhow::Error>(Err(None));
            }
            s.save(request, &editor)?
        };
        // Sending may wait out a briefly held SDK core.
        if let Some(site) = launch_site {
            if let Err(refusal) = crate::launch_site::apply(&shared, &principal, site) {
                return Ok(Err(Some(refusal)));
            }
        }
        Ok(Ok(document))
    })
    .await
    {
        Ok(Ok(Ok(document))) => Json(served(&state, &document)).into_response(),
        Ok(Ok(Err(None))) => (
            StatusCode::CONFLICT,
            "Positions changed elsewhere; reload before saving",
        )
            .into_response(),
        Ok(Ok(Err(Some((status, error))))) => (status, error).into_response(),
        Ok(Err(e)) => (StatusCode::BAD_REQUEST, e.to_string()).into_response(),
        Err(_) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Cannot save station positions",
        )
            .into_response(),
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    fn position() -> Coordinate {
        Coordinate {
            latitude: 43.0,
            longitude: -78.8,
            altitude_m: None,
            accuracy_m: None,
            source: Source::Manual,
        }
    }
    fn update(revision: u64) -> Update {
        Update {
            expected_revision: revision,
            ground_station: Some(position()),
            rrls: None,
            ..Default::default()
        }
    }
    #[test]
    fn the_launch_site_field_is_absent_null_or_a_site() {
        let absent: Update =
            serde_json::from_str(r#"{"expected_revision":1,"ground_station":null,"rrls":null}"#)
                .unwrap();
        assert_eq!(absent.launch_site, None, "absent: unchanged");
        let reset: Update = serde_json::from_str(
            r#"{"expected_revision":1,"ground_station":null,"rrls":null,"launch_site":null}"#,
        )
        .unwrap();
        assert_eq!(
            reset.launch_site,
            Some(None),
            "null: back to the compiled default"
        );
        let set: Update = serde_json::from_str(
            r#"{"expected_revision":1,"ground_station":null,"rrls":null,"launch_site":{"lat_deg":31.05,"lon_deg":-102.02,"alt_msl_m":880.0}}"#,
        )
        .unwrap();
        assert_eq!(set.launch_site.unwrap().unwrap().alt_msl_m, 880.0);
        // A site needs all three numbers.
        assert!(
            serde_json::from_str::<Update>(
                r#"{"expected_revision":1,"ground_station":null,"rrls":null,"launch_site":{"lat_deg":31.05,"lon_deg":-102.02}}"#
            )
            .is_err()
        );
    }
    #[test]
    fn pad_and_manual_rocket_are_stored_served_and_old_files_have_no_pad() {
        let path = temp_path("pad");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        // A file from before the pad existed: loads, with no pad and the
        // rocket in auto mode; nothing is copied from the rocket.
        fs::write(
            &path,
            r#"{"version":1,"revision":4,"ground_station":{"latitude":43.0,"longitude":-78.8,"source":"manual"},"rrls":null,"updated_at_ms":null,"updated_by":null}"#,
        )
        .unwrap();
        let mut s = Store::open(path.clone()).unwrap();
        assert_eq!(s.document.pad, None);
        assert_eq!(s.document.rocket, None);
        assert_eq!(s.document.rocket_mode, RocketMode::Auto);
        let pad = Coordinate {
            latitude: 31.05,
            longitude: -102.02,
            ..position()
        };
        let rocket = Coordinate {
            latitude: 31.06,
            ..pad.clone()
        };
        let request: Update = serde_json::from_value(serde_json::json!({
            "expected_revision": 4,
            "ground_station": null,
            "rrls": null,
            "pad": {"latitude": 31.05, "longitude": -102.02, "source": "manual"},
            "rocket": {"latitude": 31.06, "longitude": -102.02, "source": "manual"},
            "rocket_mode": "manual",
        }))
        .unwrap();
        s.save(request, "admin").unwrap();
        let reopened = Store::open(path.clone()).unwrap();
        assert_eq!(reopened.document.pad.as_ref(), Some(&pad));
        assert_eq!(reopened.document.rocket.as_ref(), Some(&rocket));
        assert_eq!(reopened.document.rocket_mode, RocketMode::Manual);
        let served = serde_json::to_value(&reopened.document).unwrap();
        assert_eq!(served["pad"]["latitude"], 31.05);
        assert_eq!(served["rocket_mode"], "manual");
        // Paired stations carry them too.
        let snapshot = reopened.snapshot();
        assert_eq!(snapshot.pad, Some(pad.clone()));
        assert_eq!(snapshot.rocket_mode, RocketMode::Manual);
        // The pad is a static, manual position.
        let fix = pad.fix("Pad");
        assert!(fix.manual && !fix.stale && fix.age_ms == 0);
        assert_eq!(fix.source, "Saved Pad (manual)");
        // An unknown mode is refused.
        assert!(
            serde_json::from_str::<Update>(
                r#"{"expected_revision":0,"ground_station":null,"rrls":null,"rocket_mode":"guess"}"#
            )
            .is_err()
        );
        fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }
    #[test]
    fn saved_coordinates_survive_restart_and_old_edits_cannot_overwrite() {
        let dir = std::env::temp_dir().join(format!(
            "station-positions-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("positions.json");
        let mut s = Store::open(path.clone()).unwrap();
        assert_eq!(s.document.revision, 0);
        let saved = s.save(update(0), "admin").unwrap();
        assert_eq!(saved.revision, 1);
        assert!(s.save(update(0), "other").is_err());
        let s = Store::open(path).unwrap();
        assert_eq!(s.document.revision, 1);
        assert_eq!(s.document.ground_station.unwrap().latitude, 43.0);
        fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn bad_coordinates_and_oversized_files_are_rejected() {
        let mut p = position();
        for v in [f64::NAN, f64::INFINITY, 91.0] {
            p.latitude = v;
            assert!(p.validate().is_err());
        }
        // (0, 0) is no fix: never saved as a station, pad or rocket position.
        p.latitude = 0.0;
        p.longitude = 0.0;
        assert!(p.validate().is_err());
        let dir = std::env::temp_dir().join(format!(
            "station-position-bounds-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("positions.json");
        fs::write(&path, vec![b' '; MAX_BYTES as usize + 1]).unwrap();
        assert!(Store::open(path).is_err());
        fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn a_file_saved_with_a_zero_zero_position_loads_without_it() {
        let path = temp_path("null-island");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let zero = r#"{"latitude":0.0,"longitude":0.0}"#;
        fs::write(
            &path,
            format!(
                r#"{{"version":1,"revision":3,"ground_station":{zero},"rrls":{{"latitude":43.0,"longitude":-78.8}},"pad":{zero},"rocket":{zero},"updated_at_ms":null,"updated_by":null}}"#
            ),
        )
        .unwrap();
        let s = Store::open(path.clone()).unwrap();
        assert_eq!(s.document.revision, 3);
        assert!(s.document.ground_station.is_none());
        assert!(s.document.pad.is_none() && s.document.rocket.is_none());
        assert_eq!(s.document.rrls.as_ref().unwrap().latitude, 43.0);
        fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }
    #[test]
    fn static_position_is_labelled_manual_and_has_no_gps_datum() {
        let fix = position().fix("RRLS");
        assert!(fix.manual && !fix.stale);
        assert_eq!(fix.altitude_reference, AltitudeReference::Unknown);
        // Sent over the radio as a saved (version 2) position, never as live GPS.
        assert_eq!(super::super::encode_position(&fix).unwrap()[0], 2);
    }
    #[test]
    fn paired_content_excludes_local_metadata_and_rejects_concurrent_edits() {
        let dir = std::env::temp_dir().join(format!(
            "station-position-pairing-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let path = dir.join("positions.json");
        let mut s = Store::open(path.clone()).unwrap();
        let expected = s.snapshot();
        let remote = SavedPositions {
            ground_station: None,
            rrls: Some(position()),
            ..Default::default()
        };
        s.save(update(0), "local admin").unwrap();
        assert!(s.compare_and_save(&expected, remote.clone()).is_err());
        assert_eq!(s.document.updated_by.as_deref(), Some("local admin"));
        let current = s.snapshot();
        s.compare_and_save(&current, remote.clone()).unwrap();
        assert_eq!(Store::open(path.clone()).unwrap().snapshot(), remote);
        let value = serde_json::to_value(&remote).unwrap();
        assert_eq!(value.as_object().unwrap().len(), 2);
        assert!(value.get("revision").is_none());
        // A failed durable replacement cannot publish a new in-memory value.
        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        assert!(
            s.compare_and_save(&remote, SavedPositions::default())
                .is_err()
        );
        assert_eq!(s.snapshot(), remote);
        fs::remove_dir_all(dir).unwrap();
    }
    fn temp_path(tag: &str) -> PathBuf {
        std::env::temp_dir()
            .join(format!(
                "station-position-{tag}-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ))
            .join("positions.json")
    }
    #[test]
    fn saving_one_station_keeps_the_other_and_stale_drafts_change_nothing() {
        let path = temp_path("independent");
        let mut s = Store::open(path.clone()).unwrap();
        let rrls = Coordinate {
            latitude: 42.9,
            longitude: -78.7,
            accuracy_m: Some(9.0),
            source: Source::DeviceLocation,
            ..position()
        };
        s.save(
            Update {
                expected_revision: 0,
                ground_station: None,
                rrls: Some(rrls.clone()),
                ..Default::default()
            },
            "rrls admin",
        )
        .unwrap();
        // The GroundStation row is edited from a draft that carries the saved RRLS row.
        let saved = s
            .save(
                Update {
                    rrls: Some(rrls.clone()),
                    ..update(1)
                },
                "gs admin",
            )
            .unwrap();
        assert_eq!(saved.rrls.as_ref(), Some(&rrls));
        assert_eq!(saved.ground_station.as_ref(), Some(&position()));
        // A draft loaded before that save is rejected without touching either row.
        let stale = Update {
            expected_revision: 1,
            ground_station: None,
            rrls: None,
            ..Default::default()
        };
        assert!(s.save(stale, "late").is_err());
        let reopened = Store::open(path.clone()).unwrap();
        assert_eq!(reopened.document.revision, 2);
        assert_eq!(reopened.snapshot().rrls, Some(rrls));
        assert_eq!(reopened.snapshot().ground_station, Some(position()));
        assert_eq!(reopened.document.updated_by.as_deref(), Some("gs admin"));
        assert!(reopened.document.updated_at_ms.is_some());
        fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }
    #[test]
    fn requests_validate_ranges_sources_and_unknown_fields() {
        let ok: Update = serde_json::from_str(
            r#"{"expected_revision":3,"ground_station":{"latitude":-90,"longitude":180,"altitude_m":-10.5,"accuracy_m":4.2,"source":"device_location"},"rrls":null}"#,
        )
        .unwrap();
        let gs = ok.ground_station.unwrap();
        assert_eq!(gs.source, Source::DeviceLocation);
        assert!(gs.validate().is_ok());
        for bad in [
            r#"{"expected_revision":0,"ground_station":null,"rrls":null,"extra":1}"#,
            r#"{"expected_revision":0,"ground_station":{"latitude":1,"longitude":2,"source":"gps"},"rrls":null}"#,
            r#"{"expected_revision":0,"ground_station":{"latitude":"43,1","longitude":2},"rrls":null}"#,
        ] {
            assert!(serde_json::from_str::<Update>(bad).is_err(), "{bad}");
        }
        let mut p = position();
        p.longitude = -180.5;
        assert!(p.validate().is_err());
        p = position();
        p.altitude_m = Some(150_000.0);
        assert!(p.validate().is_err());
        p = position();
        p.accuracy_m = Some(-1.0);
        assert!(p.validate().is_err());
        p = position();
        p.accuracy_m = Some(f64::NAN);
        assert!(p.validate().is_err());
    }
    #[test]
    fn saved_fix_labels_device_location_and_keeps_its_accuracy() {
        let fix = Coordinate {
            accuracy_m: Some(12.0),
            source: Source::DeviceLocation,
            ..position()
        }
        .fix("GroundStation");
        assert_eq!(fix.source, "Saved GroundStation (device location)");
        assert_eq!(fix.accuracy_m, Some(12.0));
        assert_eq!(position().fix("RRLS").source, "Saved RRLS (manual)");
        // A copied live station fix is still a saved fallback, never a GPS lock.
        let copied: Coordinate = serde_json::from_str(
            r#"{"latitude":43.0012,"longitude":-78.7891,"altitude_m":181.5,"accuracy_m":2.6,"source":"station_gps"}"#,
        )
        .unwrap();
        assert!(copied.validate().is_ok());
        let fix = copied.fix("RRLS");
        assert_eq!(fix.source, "Saved RRLS (station GPS)");
        assert!(fix.manual && !fix.stale);
        assert_eq!(fix.altitude_reference, AltitudeReference::Unknown);
        assert_eq!(fix.accuracy_m, Some(2.6));
    }
    #[test]
    fn fresh_station_gps_wins_and_saved_positions_are_only_fallbacks() {
        let live = |stale: bool| Fix {
            latitude: 43.1,
            longitude: -78.9,
            altitude_m: Some(180.0),
            altitude_reference: AltitudeReference::MeanSeaLevel,
            accuracy_m: Some(3.0),
            geoid_separation_m: None,
            age_ms: if stale { 20_000 } else { 500 },
            stale,
            source: "RRLS GPS".into(),
            manual: false,
        };
        let saved = Some(position().fix("RRLS"));
        let chosen = super::super::station_position(Some(live(false)), saved.clone()).unwrap();
        assert!(!chosen.manual && chosen.latitude == 43.1);
        let chosen = super::super::station_position(Some(live(true)), saved.clone()).unwrap();
        assert!(chosen.manual && chosen.latitude == 43.0);
        let chosen = super::super::station_position(None, saved).unwrap();
        assert!(chosen.manual);
        let chosen = super::super::station_position(Some(live(true)), None).unwrap();
        assert!(chosen.stale && !chosen.manual);
        assert!(super::super::station_position(None, None).is_none());
    }
}
