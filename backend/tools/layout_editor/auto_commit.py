"""Auto-commit of edited forms and selection handlers."""
import json
import sys
from pathlib import Path

import tkinter as tk
from tkinter import colorchooser, filedialog, messagebox, ttk

from layout_gui_common import *  # noqa: F401,F403


class AutoCommitMixin:
    # ------------------------
    # Auto-commit (no Update buttons)
    # ------------------------
    def _commit_current_tab(self) -> None:
        current = self.notebook.index(self.notebook.select())
        if current == 0:
            self._commit_main_tabs_form()
        elif current == 1:
            self._commit_data_form()
        elif current == 2:
            self._commit_conn_form()
        elif current == 3:
            self._commit_network_form()
        elif current == 4:
            self._commit_action_form()
        elif current == 5:
            try:
                self._commit_fill_targets_form()
            except ValueError:
                pass
        elif current == 6:
            self._commit_state_form()
        elif current == 7:
            self._commit_battery_form()

    def _commit_main_tabs_form(self) -> None:
        self.data["main_tabs"] = [tab for tab in self.data.get("main_tabs", []) if str(tab).strip()]
        try:
            self.data["version"] = max(1, int(self.layout_version.get().strip()))
        except ValueError:
            self.data["version"] = 1
        branding = self.data.setdefault("branding", {})
        branding["app_name"] = self.branding_app_name.get().strip() or None
        branding["dashboard_title"] = self.branding_dashboard_title.get().strip() or None
        tab_labels = {
            tab_id: entry.get().strip()
            for tab_id, entry in self.tab_label_entries.items()
            if entry.get().strip()
        }
        branding["tab_labels"] = tab_labels
        theme = self.data.setdefault("theme", {})
        for key, entry in self.theme_entries.items():
            theme[key] = entry.get().strip() or default_layout()["theme"][key]
        theme["main_tab_accents"] = {
            tab_id: entry.get().strip()
            for tab_id, entry in self.theme_tab_accent_entries.items()
            if entry.get().strip()
        }

    def _commit_network_form(self) -> None:
        self.data["network_tab"] = {
            "enabled": bool(self.network_enabled.get()),
            "title": self.network_title.get().strip() or None,
            "expected_boards": [
                sender_id
                for _label, sender_id in EXPECTED_BOARD_OPTIONS
                if self.network_expected_board_vars[sender_id].get()
            ],
        }

    def _on_tab_changed(self, _event=None) -> None:
        if self._suspend_events:
            return
        self.after_idle(self._commit_current_tab)

    def _commit_data_form(self) -> None:
        data_tab = self.data.setdefault("data_tab", {})
        data_tab["sender_split_data_types"] = self._clean_channels(
            self._split_list(self.data_sender_split_types.get())
        )
        idx = self._data_selected_idx
        if idx is None or idx >= len(self.data["data_tab"]["tabs"]):
            return
        self._commit_current_data_subtab()
        self._commit_current_data_chart_group()
        self._commit_current_data_summary_item()
        self._sync_data_formatter_channels()
        existing = self.data["data_tab"]["tabs"][idx]
        updated = {
            "id": self.data_id.get().strip(),
            "label": self.data_label.get().strip(),
            "channels": self._clean_channels(self._split_list(self.data_channels.get())),
            "chart": {"enabled": bool(self.data_chart.get())},
        }
        for key in ("subtabs", "chart_groups"):
            if key in existing:
                updated[key] = existing[key]
        labels = self._boolean_labels_from_form()
        if labels:
            updated["boolean_labels"] = labels
        channel_labels = self._channel_labels_from_form()
        if channel_labels:
            updated["channel_boolean_labels"] = channel_labels
        if any(self._data_channel_formatters):
            updated["channel_formatters"] = [
                formatter or {} for formatter in self._data_channel_formatters
            ]
        self.data["data_tab"]["tabs"][idx] = updated

    def _commit_conn_form(self) -> None:
        idx = self._conn_selected_idx
        if idx is None or idx >= len(self.data["connection_tab"]["sections"]):
            return
        self.data["connection_tab"]["sections"][idx] = {
            "kind": self.conn_kind.get(),
            "title": self.conn_title.get().strip(),
        }

    def _commit_action_form(self) -> None:
        self._store_actions_defaults()
        idx = self._actions_selected_idx
        if idx is None or idx >= len(self.data["actions_tab"]["actions"]):
            return
        self.data["actions_tab"]["actions"][idx] = self._action_from_form()
        if self.widget_actions_available.size() > 0:
            self._refresh_widget_actions(self._widget_actions_selected_cmds)

    def _commit_state_form(self) -> None:
        e_idx = self._state_entry_selected_idx
        if e_idx is None or e_idx >= len(self.data["state_tab"]["states"]):
            return
        states = self._split_list(self.state_states.get())
        self.data["state_tab"]["states"][e_idx]["states"] = states

        sections = self.data["state_tab"]["states"][e_idx]["sections"]
        s_idx = self._state_section_selected_idx
        if s_idx is not None and s_idx < len(sections):
            sections[s_idx]["title"] = self.section_title.get().strip()
            sections[s_idx]["value_layout"] = self.section_value_layout.get() or "auto"
            style = self._style_dict(
                [
                    ("background", self.section_bg),
                    ("border", self.section_border),
                    ("title_color", self.section_title_color),
                ]
            )
            if style:
                sections[s_idx]["style"] = style
            else:
                sections[s_idx].pop("style", None)

            widgets = sections[s_idx].get("widgets", [])
            w_idx = self._state_widget_selected_idx
            if w_idx is not None and w_idx < len(widgets):
                widgets[w_idx] = self._widget_from_form()

    def _commit_battery_form(self) -> None:
        battery = self.data.setdefault("battery", {})
        estimator = battery.setdefault("estimator", {})
        try:
            estimator["window_seconds"] = max(30, int(self.battery_window_seconds.get().strip()))
        except ValueError:
            estimator["window_seconds"] = 300
        try:
            estimator["min_drop_rate_v_per_min"] = max(0.0, float(self.battery_min_drop.get().strip()))
        except ValueError:
            estimator["min_drop_rate_v_per_min"] = 0.005
        idx = self._battery_selected_idx
        sources = battery.setdefault("sources", [])
        if idx is None or idx >= len(sources):
            return
        sources[idx] = self._battery_from_form()

    def _on_data_select(self) -> None:
        if self._suspend_events:
            return
        new_idx = self._selected_index(self.data_list)
        self._commit_data_form()
        if new_idx is None:
            return
        self._data_selected_idx = new_idx
        self._load_data_item()

    def _on_conn_select(self) -> None:
        if self._suspend_events:
            return
        new_idx = self._selected_index(self.conn_list)
        self._commit_conn_form()
        if new_idx is None:
            return
        self._conn_selected_idx = new_idx
        self._load_conn_item()

    def _on_action_select(self) -> None:
        if self._suspend_events:
            return
        new_idx = self._selected_index(self.actions_list)
        self._commit_action_form()
        if new_idx is None:
            return
        self._actions_selected_idx = new_idx
        self._load_action_item()

    def _on_state_entry_select(self) -> None:
        if self._suspend_events:
            return
        new_idx = self._selected_index(self.state_entry_list)
        self._commit_state_form()
        if new_idx is None:
            return
        self._state_entry_selected_idx = new_idx
        self._load_state_entry()

    def _on_section_select(self) -> None:
        if self._suspend_events:
            return
        new_idx = self._selected_index(self.section_list)
        self._commit_state_form()
        if new_idx is None:
            return
        e_idx = self._state_entry_selected_idx
        if e_idx is None:
            e_idx = self._selected_index(self.state_entry_list)
        if e_idx is None:
            return
        self._state_section_selected_idx = new_idx
        self._load_section_for(e_idx, new_idx)

    def _on_widget_select(self) -> None:
        if self._suspend_events:
            return
        new_idx = self._selected_index(self.widget_list)
        self._commit_state_form()
        if new_idx is None:
            return
        self._state_widget_selected_idx = new_idx
        self._load_widget_from_selection()

    def _on_battery_select(self) -> None:
        if self._suspend_events:
            return
        new_idx = self._selected_index(self.battery_list)
        self._commit_battery_form()
        if new_idx is None:
            return
        self._battery_selected_idx = new_idx
        self._load_battery_item()

    def _with_suspended_events(self, callback) -> None:
        prev = self._suspend_events
        self._suspend_events = True
        try:
            callback()
        finally:
            self._suspend_events = prev
