//! How the landing estimate converged (docs/apogee-planner.md, "landing
//! convergence"): the landing trace kept in the live prediction's
//! post-landing records (live_prediction/recovery.rs), on the review's time
//! base, with each estimate's error against where the rocket came down.
use serde_json::{Value, json};

/// The newest post-landing record's trace (None without one or with no entries).
pub(crate) fn convergence(records: &[Value], zero: Option<i64>) -> Option<Value> {
    let trace = records
        .iter()
        .filter(|r| r["stage"] == "post_landing")
        .filter_map(|r| r["output"]["landing_trace"].as_object())
        .filter(|t| {
            t.get("entries")
                .and_then(Value::as_array)
                .is_some_and(|e| !e.is_empty())
        })
        .last()?;
    let entries = trace.get("entries")?.as_array()?;
    let z = zero.or_else(|| entries.first().and_then(|e| e["t_ms"].as_i64()));
    let points: Vec<Value> = entries
        .iter()
        .map(|e| {
            let t = e["t_ms"].as_i64().unwrap_or(0);
            json!({"t_s": ((t - z.unwrap_or(t)) as f64 / 100.0).round() / 10.0, "source": e["source"], "label": e["label"],
                "lat_deg": e["lat_deg"], "lon_deg": e["lon_deg"], "error_m": e["error_m"]})
        })
        .collect();
    let mut last = serde_json::Map::new();
    for p in &points {
        if let Some(s) = p["source"].as_str() {
            last.insert(
                s.to_owned(),
                json!({"label": p["label"], "t_s": p["t_s"], "error_m": p["error_m"]}),
            );
        }
    }
    Some(
        json!({"actual": trace.get("actual").cloned().unwrap_or(Value::Null), "points": points, "last_by_source": last,
        "note": trace.get("note").cloned().unwrap_or(Value::Null)}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_newest_post_landing_trace_is_put_on_the_review_clock() {
        let rec = |entries: Value| json!({"stage": "post_landing", "output": {"landing_trace": {"actual": {"lat_deg": 31.0, "lon_deg": -102.0}, "entries": entries}}});
        let records = vec![
            json!({"stage": "in_flight", "output": {}}),
            rec(
                json!([{"source": "in_flight_estimate", "t_ms": 1_000, "lat_deg": 31.001, "lon_deg": -102.0, "error_m": 111.0}]),
            ),
            rec(json!([
                {"source": "in_flight_estimate", "label": "Live", "t_ms": 1_000, "lat_deg": 31.001, "lon_deg": -102.0, "error_m": 111.0},
                {"source": "post_landing", "label": "After", "t_ms": 61_000, "lat_deg": 31.0, "lon_deg": -102.0, "error_m": 0.0}])),
            rec(json!([])),
        ];
        let c = convergence(&records, Some(0)).unwrap();
        assert_eq!(c["points"].as_array().unwrap().len(), 2);
        assert_eq!(c["points"][1]["t_s"], 61.0);
        assert_eq!(c["last_by_source"]["post_landing"]["error_m"], 0.0);
        assert_eq!(c["actual"]["lat_deg"], 31.0);
        assert!(convergence(&records[..1], None).is_none());
    }
}
