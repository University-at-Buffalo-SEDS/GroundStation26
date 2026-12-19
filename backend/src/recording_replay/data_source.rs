//! Which data a replay reads, and the best saved data for each flight.
//!
//! A flight's launch capture holds the station's own recorded telemetry. When
//! a board's SD launch file reached the station afterwards (the FC's network
//! download after landing, or a manual SD import; `recording_store::board_sd`)
//! it sits in the capture folder, and `merge-sd.<capture>` replays both: the
//! board's full-rate rows beside the station's radio and ground rows. That is
//! the best data a flight has, so `GET /api/recordings/flights` offers it first
//! and labels it; the capture alone is the fallback. The station decides and
//! names the source; clients show the label.
//!
//! Read only: nothing here writes a recording, a capture or live state.
use super::sources::{self, Source};
use crate::recording_store::{self, EventKind, ListedKind};
use crate::{auth::Permission, recording_export, state::AppState};
use axum::{
    extract::State,
    http::HeaderMap,
    response::{IntoResponse, Response},
};
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::sync::Arc;

/// Flights listed, newest first.
const MAX_FLIGHTS: usize = 32;

/// The data a replay id reads.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct DataSource {
    /// `board_sd_merged` (board SD files with the station's recording),
    /// `board_sd` (board SD files alone), `ground_station` (the station's
    /// recording), `attachment` (a file saved beside a capture) or
    /// `fire_archive`.
    pub kind: String,
    /// What a client shows, e.g. "FC SD card + ground station recording".
    pub label: String,
    /// Boards whose SD files the replay reads.
    pub boards: Vec<String>,
}

impl DataSource {
    fn new(kind: &str, label: impl Into<String>, boards: Vec<String>) -> Self {
        Self {
            kind: kind.into(),
            label: label.into(),
            boards,
        }
    }
    fn ground_station() -> Self {
        Self::new("ground_station", "Ground station recording", Vec::new())
    }
}

/// "FC SD card", "DAQ and FC SD cards".
fn sd_label(boards: &[String]) -> String {
    match boards {
        [one] => format!("{one} SD card"),
        [rest @ .., last] => format!("{} and {last} SD cards", rest.join(", ")),
        [] => "SD card".into(),
    }
}

/// Boards with an SD file attached to the capture, sorted, once each.
async fn attached_boards(root: &Path, capture_id: &str) -> Vec<String> {
    let Some(folder) = sources::capture_folder(root, capture_id).await else {
        return Vec::new();
    };
    let db = folder.join(recording_store::CAPTURE_FILE);
    let mut boards: Vec<String> = sources::attached_sd_files(&db)
        .into_iter()
        .map(|(board, _, _)| board)
        .collect();
    boards.sort();
    boards.dedup();
    boards
}

/// The data `source` reads, from the files that are on disk now.
pub(crate) async fn describe(root: &Path, source: &Source) -> DataSource {
    match source {
        Source::MergeSd(capture) => {
            let boards = attached_boards(root, capture).await;
            if boards.is_empty() {
                // No SD file arrived: the merge is the capture alone.
                DataSource::ground_station()
            } else {
                let label = format!("{} + ground station recording", sd_label(&boards));
                DataSource::new("board_sd_merged", label, boards)
            }
        }
        Source::SdOnly(capture) => {
            let boards = attached_boards(root, capture).await;
            DataSource::new("board_sd", sd_label(&boards), boards)
        }
        Source::Fire(_) => DataSource::new("fire_archive", "Fire archive", Vec::new()),
        Source::File(_) if source.kind() == "attachment" => {
            DataSource::new("attachment", "File saved with the capture", Vec::new())
        }
        Source::File(_) | Source::Range { .. } => DataSource::ground_station(),
    }
}

/// [`describe`] for a replay id; `None` for an id that names nothing.
pub(crate) async fn describe_id(state: &AppState, id: &str) -> Option<DataSource> {
    let source = Source::parse(id)?;
    Some(describe(&recording_export::directory(state), &source).await)
}

/// One way to replay a flight.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Alternative {
    pub replay_id: String,
    pub data_source: DataSource,
}

/// A saved flight and the best data to replay it from.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Flight {
    pub capture_id: String,
    pub label: String,
    pub event_type: EventKind,
    pub station_mode: String,
    pub simulated: bool,
    pub window_start_ms: i64,
    pub window_end_ms: i64,
    /// The best source: the capture merged with its board SD files when any
    /// arrived, else the capture.
    pub replay_id: String,
    pub data_source: DataSource,
    /// The other sources of the same flight (the station's recording alone,
    /// the SD files alone), best first.
    pub alternatives: Vec<Alternative>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Flights {
    pub flights: Vec<Flight>,
    /// The session may put a replay on the stream programme (stream manager).
    pub can_broadcast: bool,
}

/// Launch and HITL captures, newest first, each with its best source.
pub(crate) async fn flights(root: &Path) -> Vec<Flight> {
    let mut out = Vec::new();
    for listed in recording_store::list_captures(root) {
        if out.len() >= MAX_FLIGHTS {
            break;
        }
        if !matches!(listed.kind, ListedKind::Capture)
            || !matches!(listed.event_type, Some(EventKind::Launch | EventKind::Hitl))
        {
            continue;
        }
        let Some(manifest) = listed
            .path
            .parent()
            .and_then(recording_store::read_manifest)
        else {
            continue;
        };
        let capture = listed.id.clone();
        let merged = Source::MergeSd(capture.clone());
        let ground = Alternative {
            replay_id: capture.clone(),
            data_source: DataSource::ground_station(),
        };
        let merged_source = describe(root, &merged).await;
        let (best, alternatives) = if merged_source.kind == "board_sd_merged" {
            let sd_only = Source::SdOnly(capture.clone());
            let sd_only = Alternative {
                replay_id: format!("sd-only.{capture}"),
                data_source: describe(root, &sd_only).await,
            };
            (
                Alternative {
                    replay_id: format!("merge-sd.{capture}"),
                    data_source: merged_source,
                },
                vec![ground, sd_only],
            )
        } else {
            (ground, Vec::new())
        };
        out.push(Flight {
            capture_id: capture,
            label: manifest.label,
            event_type: manifest.event_type,
            station_mode: manifest.station_mode,
            simulated: manifest.simulated,
            window_start_ms: manifest.window_start_ms,
            window_end_ms: manifest.window_end_ms,
            replay_id: best.replay_id,
            data_source: best.data_source,
            alternatives,
        });
    }
    out
}

/// `GET /api/recordings/flights`: saved flights with the best data to replay
/// each from. Read only, for anyone who may view data (stream managers
/// included); `can_broadcast` says whether this session may put one on the
/// stream programme.
pub async fn list(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    let principal =
        match crate::web::authorize_headers(&state, &headers, Permission::ViewData).await {
            Ok(principal) => principal,
            Err(response) => return response,
        };
    let root = recording_export::directory(&state);
    let list = Flights {
        flights: flights(&root).await,
        can_broadcast: principal.can_manage_stream(),
    };
    // Each flight's small altitude chart (`recording_preview`, cached).
    let mut body = serde_json::to_value(&list).unwrap_or_default();
    if let Some(rows) = body["flights"].as_array_mut() {
        for (row, f) in rows.iter_mut().zip(&list.flights) {
            row["preview"] =
                crate::recording_preview::flight(&root, &f.capture_id, &f.replay_id).await;
        }
    }
    super::json(body).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_name_every_board() {
        assert_eq!(sd_label(&["FC".into()]), "FC SD card");
        assert_eq!(
            sd_label(&["DAQ".into(), "FC".into()]),
            "DAQ and FC SD cards"
        );
        assert_eq!(
            sd_label(&["A".into(), "B".into(), "C".into()]),
            "A, B and C SD cards"
        );
    }
}
