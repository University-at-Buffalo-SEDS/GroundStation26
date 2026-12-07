//! `watch/action-labels`: every label a watch can show in its Actions tab,
//! across every station mode: each section's header label and each
//! watch-eligible action's button label (the served layout's, else the
//! catalog's). The UI's watch label-fit tests (Apple WatchCore, Wear core)
//! read this file, so a label added or lengthened here is checked against
//! the smallest supported watches.

use super::*;
use crate::sequences::control_section;
use crate::watch::{command_watch_eligible, watch_label};

pub(super) fn watch_action_labels(out: &mut Fixtures) {
    let mut actions: std::collections::BTreeSet<(String, String, &'static str)> =
        Default::default();
    for mode in [
        Mode::Normal,
        Mode::Hitl,
        Mode::TestFire,
        Mode::Testing,
        Mode::IntegratedGroundTest,
    ] {
        let _mode = thread_mode(mode);
        let layout = crate::layout::load_layout_for_mode(mode).expect("shipped layout");
        let layout_actions = &layout.actions_tab.actions;
        let listed = layout_actions.iter().map(|a| a.cmd.as_str());
        let catalog = crate::sequences::all_command_names();
        for cmd in listed.chain(catalog.iter().copied()) {
            let Some(section) = control_section(cmd) else {
                continue;
            };
            if !command_watch_eligible(cmd) {
                continue;
            }
            let layout_label = layout_actions
                .iter()
                .find(|a| a.cmd == cmd)
                .map(|a| a.label.as_str());
            actions.insert((
                cmd.to_string(),
                watch_label(cmd, layout_label),
                section.id(),
            ));
        }
    }
    let actions: Vec<Value> = actions
        .into_iter()
        .map(|(cmd, label, section)| json!({"cmd": cmd, "label": label, "section": section}))
        .collect();
    out.add(
        "watch/action-labels",
        json!({
            "section_labels": crate::station_mode::profile::section_labels(),
            "actions": actions,
        }),
    );
}
