use super::*;

/// The SEDS layouts name what the UI used to hard-code: the HITL
/// interlock labels, the GPS types and the fill-target fluids.
#[test]
fn shipped_layouts_name_the_seds_bindings() {
    for file in [
        DEFAULT_LAYOUT_PATH,
        DEFAULT_HITL_LAYOUT_PATH,
        DEFAULT_TEST_FIRE_LAYOUT_PATH,
    ] {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(file);
        let layout: LayoutConfig = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        let labels: Vec<(&str, &str)> = layout
            .actions_tab
            .controls
            .iter()
            .map(|c| (c.cmd.as_str(), c.label.as_str()))
            .collect();
        // The interlock toggles exist only in HITL (only that build has the
        // commands), so only the HITL layout names them.
        if file == DEFAULT_HITL_LAYOUT_PATH {
            assert_eq!(
                labels,
                [
                    (
                        "TogglePlumbingDelayInterlock",
                        "Retraction minimum 25 seconds"
                    ),
                    ("ToggleChecklistInterlock", "Checklist enforcement"),
                    ("ToggleSupplyInterlock", "Nitrogen/nitrous one at a time"),
                    ("ToggleBoardStateProofInterlock", "Board state checks"),
                ],
            );
        } else {
            assert!(labels.is_empty(), "{file}");
        }
        assert_eq!(
            layout.gps,
            Some(GpsLayout {
                data_types: vec![
                    "GPS_NAV".into(),
                    "GPS_DATA".into(),
                    "GPS".into(),
                    "ROCKET_GPS".into(),
                ],
                lat_index: 0,
                lon_index: 1,
                alt_index: 2,
            }),
            "{file}"
        );
        let fluids: Vec<(&str, &str)> = layout
            .actions_tab
            .fill_target_fluids
            .iter()
            .map(|f| (f.id.as_str(), f.label.as_str()))
            .collect();
        assert_eq!(
            fluids,
            [("nitrogen", "Nitrogen"), ("nitrous", "Nitrous")],
            "{file}"
        );
    }
}

/// A layout without the optional bindings still loads and serves none of
/// them, so the UI keeps its built-in values.
#[test]
fn optional_bindings_are_omitted_when_absent() {
    let mut value: serde_json::Value = serde_json::from_slice(
        &std::fs::read(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(DEFAULT_LAYOUT_PATH))
            .unwrap(),
    )
    .unwrap();
    let root = value.as_object_mut().unwrap();
    root.remove("gps");
    root.remove("watch_items");
    root.remove("live_summary");
    let actions = root["actions_tab"].as_object_mut().unwrap();
    actions.remove("controls");
    actions.remove("fill_target_fluids");
    let layout: LayoutConfig = serde_json::from_value(value).unwrap();
    let served = serde_json::to_value(&layout).unwrap();
    for key in ["gps", "watch_items", "live_summary"] {
        assert!(served.get(key).is_none(), "{key}");
    }
    for key in ["controls", "fill_target_fluids"] {
        assert!(served["actions_tab"].get(key).is_none(), "{key}");
    }
}

/// Every shipped layout names its lock-screen readings, with labels and
/// units, from channels it already binds for the watch.
#[test]
fn shipped_layouts_name_their_live_summary_readings() {
    for file in [
        DEFAULT_LAYOUT_PATH,
        DEFAULT_HITL_LAYOUT_PATH,
        DEFAULT_TEST_FIRE_LAYOUT_PATH,
    ] {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(file);
        let layout: LayoutConfig = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        let items = &layout.live_summary;
        assert!(
            !items.is_empty() && items.len() <= MAX_LIVE_SUMMARY_ITEMS,
            "{file}: {}",
            items.len()
        );
        let watched: Vec<&WatchChannel> = layout
            .watch_items
            .iter()
            .flat_map(|w| &w.channels)
            .collect();
        for item in items {
            assert!(
                !item.label.trim().is_empty() && !item.unit.trim().is_empty(),
                "{file}: {item:?}"
            );
            assert!(item.decimals <= 6, "{file}: {item:?}");
            assert!(!item.channels.is_empty(), "{file}: {}", item.label);
            for channel in &item.channels {
                assert!(
                    watched.contains(&channel),
                    "{file}: {} reads {channel:?}, which no watch item binds",
                    item.label
                );
            }
        }
        let mut normalized = items.clone();
        normalize_live_summary(&mut normalized);
        assert_eq!(&normalized, items, "{file} is already normal");
    }
}

#[test]
fn live_summary_drops_unusable_readings_and_keeps_four() {
    let channel = |dt: &str| WatchChannel {
        data_type: dt.into(),
        sender_id: None,
        index: 0,
    };
    let item = |label: &str, channels: Vec<WatchChannel>| LiveSummaryItem {
        label: label.into(),
        unit: " psi ".into(),
        decimals: 9,
        channels,
    };
    let mut items = vec![
        item("  ", vec![channel("A")]),
        item("No channel", vec![channel(" ")]),
        item(" One ", vec![channel("A"), channel("")]),
        item("Two", vec![channel("B")]),
        item("Three", vec![channel("C")]),
        item("Four", vec![channel("D")]),
        item("Five", vec![channel("E")]),
    ];
    normalize_live_summary(&mut items);
    let labels: Vec<&str> = items.iter().map(|i| i.label.as_str()).collect();
    assert_eq!(labels, ["One", "Two", "Three", "Four"]);
    assert_eq!(items[0].channels, vec![channel("A")]);
    assert_eq!((items[0].unit.as_str(), items[0].decimals), ("psi", 6));
    // Decimals default to one when a layout leaves them out.
    let parsed: LiveSummaryItem = serde_json::from_value(
        serde_json::json!({"label": "Tank", "channels": [{"data_type": "A"}]}),
    )
    .unwrap();
    assert_eq!(
        (
            parsed.unit.as_str(),
            parsed.decimals,
            parsed.channels[0].index
        ),
        ("", 1, 0)
    );
}
