//! `GET /api/credits`: everything this station uses that needs credit, as one
//! generic list for the UI's About page (map imagery, terrain, buildings and
//! the station-side libraries). The UI renders the list as given; it holds no
//! source names of its own. No permission (like `/tiles`): it is the same for
//! every caller and carries no station data.
use crate::state::AppState;
use axum::{Json, Router, http::header, response::IntoResponse, routing::get};
use serde::Serialize;
use serde_json::{Value, json};
use std::sync::Arc;

#[derive(Clone, Debug, Serialize)]
pub struct Credit {
    pub id: &'static str,
    /// `map_data` or `software`.
    pub kind: &'static str,
    pub name: &'static str,
    /// The attribution line to show.
    pub text: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub license: Option<&'static str>,
}

pub fn credits() -> Vec<Credit> {
    vec![
        Credit {
            id: "imagery",
            kind: "map_data",
            name: crate::terrain::IMAGERY_SOURCE_NAME,
            text: crate::terrain::IMAGERY_ATTRIBUTION,
            url: Some("https://www.esri.com/en-us/legal/terms/full-master-agreement"),
            license: Some("Esri terms of use"),
        },
        Credit {
            id: "terrain",
            kind: "map_data",
            name: crate::terrain::DEM_SOURCE_NAME,
            text: crate::terrain::DEM_ATTRIBUTION,
            url: Some("https://github.com/tilezen/joerd/blob/master/docs/attribution.md"),
            license: Some("Open data, attribution required"),
        },
        Credit {
            id: "buildings",
            kind: "map_data",
            name: crate::buildings::SOURCE_NAME,
            text: crate::buildings::ATTRIBUTION,
            url: Some(crate::buildings::SOURCE_URL),
            license: Some(crate::buildings::LICENSE),
        },
        Credit {
            id: "tokio",
            kind: "software",
            name: "Tokio",
            text: "Tokio asynchronous runtime",
            url: Some("https://tokio.rs"),
            license: Some("MIT"),
        },
        Credit {
            id: "axum",
            kind: "software",
            name: "Axum",
            text: "Axum web framework",
            url: Some("https://github.com/tokio-rs/axum"),
            license: Some("MIT"),
        },
        Credit {
            id: "sqlx",
            kind: "software",
            name: "SQLx",
            text: "SQLx database toolkit",
            url: Some("https://github.com/launchbadge/sqlx"),
            license: Some("MIT or Apache-2.0"),
        },
        Credit {
            id: "sqlite",
            kind: "software",
            name: "SQLite",
            text: "SQLite database engine",
            url: Some("https://sqlite.org/copyright.html"),
            license: Some("Public domain"),
        },
    ]
}

pub(crate) fn document() -> Value {
    json!({"version": 1, "credits": credits()})
}

pub(crate) fn routes() -> Router<Arc<AppState>> {
    Router::new().route(
        "/api/credits",
        get(|| async {
            (
                [(header::CACHE_CONTROL, "public, max-age=3600")],
                Json(document()),
            )
                .into_response()
        }),
    )
}

#[cfg(test)]
mod tests {
    #[test]
    fn credits_cover_every_map_layer_with_text() {
        let doc = super::document();
        let list = doc["credits"].as_array().unwrap();
        for id in ["imagery", "terrain", "buildings"] {
            let c = list.iter().find(|c| c["id"] == id).unwrap();
            assert_eq!(c["kind"], "map_data");
            assert!(!c["text"].as_str().unwrap().is_empty() && c["url"].is_string());
        }
        assert!(list.iter().any(|c| {
            c["text"]
                .as_str()
                .unwrap()
                .contains("© OpenStreetMap contributors")
        }));
        assert!(list.iter().any(|c| c["kind"] == "software"));
    }
}
