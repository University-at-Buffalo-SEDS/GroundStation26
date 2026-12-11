"""Battery, connection and actions tab actions."""
import json
import sys
from pathlib import Path

import tkinter as tk
from tkinter import colorchooser, filedialog, messagebox, ttk

from layout_gui_common import *  # noqa: F401,F403


class ListActionsMixin:
    # ------------------------
    # Battery tab actions
    # ------------------------
    def _ensure_layout_shape(self) -> None:
        self.data.setdefault(
            "main_tabs",
            [
                "state",
                "connection-status",
                "map",
                "actions",
                "firmware-update",
                "calibration",
                "notifications",
                "warnings",
                "errors",
                "data",
                "detailed",
                "network-topology",
            ],
        )
        branding = self.data.setdefault("branding", {})
        branding.setdefault("app_name", None)
        branding.setdefault("dashboard_title", None)
        branding.setdefault("tab_labels", {})
        theme = self.data.setdefault("theme", {})
        for key, value in default_layout()["theme"].items():
            if isinstance(value, dict):
                theme.setdefault(key, {}).update(
                    {k: v for k, v in value.items() if k not in theme.get(key, {})}
                )
            else:
                theme.setdefault(key, value)
        self.data.setdefault("connection_tab", {}).setdefault("sections", [])
        network = self.data.setdefault("network_tab", {})
        network.setdefault("enabled", False)
        network.setdefault("title", "SEDSnet Network")
        network.setdefault("expected_boards", ["FC", "RF", "PB", "VB", "GB", "AB", "DAQ"])
        actions_tab = self.data.setdefault("actions_tab", {})
        actions_tab.setdefault("disable_actions_by_default", False)
        actions_tab.setdefault("show_flight_setup", True)
        actions_tab.setdefault("show_fill_targets", True)
        actions_tab.setdefault("fill_targets_require_actions_enabled", True)
        actions_tab.setdefault("actions", [])
        data_tab = self.data.setdefault("data_tab", {})
        data_tab.setdefault("sender_split_data_types", [])
        data_tab.setdefault("tabs", [])
        self.data.setdefault("state_tab", {}).setdefault("states", [])
        for entry in self.data["state_tab"]["states"]:
            for section in entry.get("sections", []) or []:
                section.setdefault("value_layout", "auto")
        battery = self.data.setdefault("battery", {})
        battery.setdefault("estimator", {})
        battery.setdefault("sources", [])
        estimator = battery["estimator"]
        estimator.setdefault("window_seconds", 300)
        estimator.setdefault("min_drop_rate_v_per_min", 0.005)

    def _load_network_tab(self) -> None:
        network = self.data.get("network_tab", {})
        self.network_enabled.set(bool(network.get("enabled", False)))
        self.network_title.delete(0, tk.END)
        self.network_title.insert(0, network.get("title", "") or "")
        expected = set(network.get("expected_boards", []) or [])
        for sender_id, var in self.network_expected_board_vars.items():
            var.set(sender_id in expected)

    def _load_main_tabs_form(self) -> None:
        if not hasattr(self, "layout_version"):
            return
        self.layout_version.delete(0, tk.END)
        self.layout_version.insert(0, str(self.data.get("version", 1)))
        branding = self.data.get("branding", {}) or {}
        self.branding_app_name.delete(0, tk.END)
        self.branding_app_name.insert(0, branding.get("app_name", "") or "")
        self.branding_dashboard_title.delete(0, tk.END)
        self.branding_dashboard_title.insert(0, branding.get("dashboard_title", "") or "")
        tab_labels = branding.get("tab_labels", {}) or {}
        for tab_id, entry in self.tab_label_entries.items():
            entry.delete(0, tk.END)
            entry.insert(0, tab_labels.get(tab_id, "") or "")
        theme = self.data.get("theme", {}) or {}
        for key, entry in self.theme_entries.items():
            entry.delete(0, tk.END)
            entry.insert(0, theme.get(key, "") or "")
        accents = theme.get("main_tab_accents", {}) or {}
        for tab_id, entry in self.theme_tab_accent_entries.items():
            entry.delete(0, tk.END)
            entry.insert(0, accents.get(tab_id, "") or "")

    def _load_battery_item(self) -> None:
        idx = self._selected_index(self.battery_list)
        if idx is None:
            return
        self._battery_selected_idx = idx
        battery = self.data.get("battery", {})
        estimator = battery.get("estimator", {})
        source = battery.get("sources", [])[idx]
        self.battery_window_seconds.delete(0, tk.END)
        self.battery_window_seconds.insert(0, str(estimator.get("window_seconds", 300)))
        self.battery_min_drop.delete(0, tk.END)
        self.battery_min_drop.insert(0, str(estimator.get("min_drop_rate_v_per_min", 0.005)))
        self.battery_id.delete(0, tk.END)
        self.battery_id.insert(0, source.get("id", ""))
        self.battery_label.delete(0, tk.END)
        self.battery_label.insert(0, source.get("label", ""))
        self.battery_sender_id.delete(0, tk.END)
        self.battery_sender_id.insert(0, source.get("sender_id", ""))
        self.battery_input_data_type.delete(0, tk.END)
        self.battery_input_data_type.insert(0, source.get("input_data_type", "BATTERY_VOLTAGE"))
        self.battery_percent_data_type.delete(0, tk.END)
        self.battery_percent_data_type.insert(0, source.get("percent_data_type", ""))
        self.battery_drop_rate_data_type.delete(0, tk.END)
        self.battery_drop_rate_data_type.insert(0, source.get("drop_rate_data_type", ""))
        self.battery_remaining_data_type.delete(0, tk.END)
        self.battery_remaining_data_type.insert(0, source.get("remaining_minutes_data_type", ""))
        self.battery_empty_voltage.delete(0, tk.END)
        self.battery_empty_voltage.insert(0, str(source.get("empty_voltage", "")))
        self.battery_nominal_voltage.delete(0, tk.END)
        self.battery_nominal_voltage.insert(0, str(source.get("nominal_voltage", "")))
        self.battery_full_voltage.delete(0, tk.END)
        self.battery_full_voltage.insert(0, str(source.get("full_voltage", "")))
        self.battery_curve_exponent.delete(0, tk.END)
        self.battery_curve_exponent.insert(0, str(source.get("curve_exponent", 1.0)))

    def _battery_from_form(self) -> dict:
        def _f(v: str, default: float) -> float:
            try:
                return float(v.strip())
            except ValueError:
                return default

        source = {
            "id": self.battery_id.get().strip(),
            "label": self.battery_label.get().strip(),
            "sender_id": self.battery_sender_id.get().strip(),
            "input_data_type": self.battery_input_data_type.get().strip() or "BATTERY_VOLTAGE",
            "percent_data_type": self.battery_percent_data_type.get().strip(),
            "drop_rate_data_type": self.battery_drop_rate_data_type.get().strip(),
            "remaining_minutes_data_type": self.battery_remaining_data_type.get().strip(),
            "empty_voltage": _f(self.battery_empty_voltage.get(), 6.3),
            "full_voltage": _f(self.battery_full_voltage.get(), 8.4),
            "curve_exponent": _f(self.battery_curve_exponent.get(), 1.0),
        }
        nominal_raw = self.battery_nominal_voltage.get().strip()
        if nominal_raw:
            try:
                source["nominal_voltage"] = float(nominal_raw)
            except ValueError:
                pass
        return source

    def _add_battery_item(self) -> None:
        self.data["battery"]["sources"].append(self._battery_from_form())
        self._refresh_lists()

    def _add_av_bay_battery_preset(self) -> None:
        self.data["battery"]["sources"].append(
            {
                "id": "av_bay",
                "label": "AV Bay Battery",
                "sender_id": "PB",
                "input_data_type": "BATTERY_VOLTAGE",
                "percent_data_type": "AV_BAY_BATTERY_PERCENT",
                "drop_rate_data_type": "AV_BAY_BATTERY_DROP_RATE_V_PER_MIN",
                "remaining_minutes_data_type": "AV_BAY_BATTERY_REMAINING_MINUTES",
                "empty_voltage": 6.3,
                "nominal_voltage": 7.4,
                "full_voltage": 8.4,
                "curve_exponent": 1.0,
            }
        )
        self._refresh_lists()

    def _add_fill_box_battery_preset(self) -> None:
        self.data["battery"]["sources"].append(
            {
                "id": "fill_box_power",
                "label": "Fill Box Power",
                "sender_id": "GB",
                "input_data_type": "BATTERY_VOLTAGE",
                "percent_data_type": "FILL_BOX_POWER_PERCENT",
                "drop_rate_data_type": "FILL_BOX_POWER_DROP_RATE_V_PER_MIN",
                "remaining_minutes_data_type": "FILL_BOX_POWER_REMAINING_MINUTES",
                "empty_voltage": 13.3,
                "nominal_voltage": 14.0,
                "full_voltage": 15.5,
                "curve_exponent": 1.0,
            }
        )
        self._refresh_lists()

    def _add_valve_board_battery_preset(self) -> None:
        self.data["battery"]["sources"].append(
            {
                "id": "valve_board",
                "label": "Valve Board Battery",
                "sender_id": "VB",
                "input_data_type": "BATTERY_VOLTAGE",
                "percent_data_type": "VALVE_BOARD_BATTERY_PERCENT",
                "drop_rate_data_type": "VALVE_BOARD_BATTERY_DROP_RATE_V_PER_MIN",
                "remaining_minutes_data_type": "VALVE_BOARD_BATTERY_REMAINING_MINUTES",
                "empty_voltage": 6.3,
                "nominal_voltage": 7.4,
                "full_voltage": 8.4,
                "curve_exponent": 1.0,
            }
        )
        self._refresh_lists()

    def _remove_battery_item(self) -> None:
        idx = self._selected_index(self.battery_list)
        if idx is None:
            return
        self.data["battery"]["sources"].pop(idx)
        self._refresh_lists()

    def _move_battery_item(self, delta: int) -> None:
        self._move_list_item(self.data["battery"]["sources"], self.battery_list, delta)

    # ------------------------
    # Connection tab actions
    # ------------------------
    def _load_conn_item(self) -> None:
        idx = self._selected_index(self.conn_list)
        if idx is None:
            return
        self._conn_selected_idx = idx
        item = self.data["connection_tab"]["sections"][idx]
        self.conn_kind.set(item.get("kind", "board_status"))
        self.conn_title.delete(0, tk.END)
        self.conn_title.insert(0, item.get("title", ""))

    def _add_conn_item(self) -> None:
        self.data["connection_tab"]["sections"].append(
            {"kind": self.conn_kind.get(), "title": self.conn_title.get().strip()}
        )
        self._refresh_lists()

    def _remove_conn_item(self) -> None:
        idx = self._selected_index(self.conn_list)
        if idx is None:
            return
        self.data["connection_tab"]["sections"].pop(idx)
        self._refresh_lists()

    def _move_conn_item(self, delta: int) -> None:
        self._move_list_item(self.data["connection_tab"]["sections"], self.conn_list, delta)

    # ------------------------
    # Actions tab actions
    # ------------------------
    def _load_action_item(self) -> None:
        idx = self._selected_index(self.actions_list)
        if idx is None:
            return
        self._actions_selected_idx = idx
        item = self.data["actions_tab"]["actions"][idx]
        self.action_label.delete(0, tk.END)
        self.action_label.insert(0, item.get("label", ""))
        self.action_cmd.delete(0, tk.END)
        self.action_cmd.insert(0, item.get("cmd", ""))
        self.action_border.delete(0, tk.END)
        self.action_border.insert(0, item.get("border", ""))
        self.action_bg.delete(0, tk.END)
        self.action_bg.insert(0, item.get("bg", ""))
        self.action_fg.delete(0, tk.END)
        self.action_fg.insert(0, item.get("fg", ""))
        self.action_illuminated.set(bool(item.get("illuminated", False)))
        self.action_spacer_before.set(bool(item.get("spacer_before", False)))
        self.action_spacer_after.set(bool(item.get("spacer_after", False)))
        self.action_new_row_before.set(bool(item.get("new_row_before", False)))
        self.action_new_row_after.set(bool(item.get("new_row_after", False)))
        self.action_spacer_row_before.set(bool(item.get("spacer_row_before", False)))
        self.action_spacer_row_after.set(bool(item.get("spacer_row_after", False)))

    def _add_action_item(self) -> None:
        self.data["actions_tab"]["actions"].append(self._action_from_form())
        self._refresh_widget_actions(self._widget_actions_selected_cmds)
        self._refresh_lists()

    def _remove_action_item(self) -> None:
        idx = self._selected_index(self.actions_list)
        if idx is None:
            return
        self.data["actions_tab"]["actions"].pop(idx)
        self._refresh_widget_actions(self._widget_actions_selected_cmds)
        self._refresh_lists()

    def _move_action_item(self, delta: int) -> None:
        self._move_list_item(self.data["actions_tab"]["actions"], self.actions_list, delta)
        self._refresh_widget_actions(self._widget_actions_selected_cmds)

    def _action_from_form(self) -> dict:
        return {
            "label": self.action_label.get().strip(),
            "cmd": self.action_cmd.get().strip(),
            "border": self.action_border.get().strip(),
            "bg": self.action_bg.get().strip(),
            "fg": self.action_fg.get().strip(),
            "illuminated": bool(self.action_illuminated.get()),
            "spacer_before": bool(self.action_spacer_before.get()),
            "spacer_after": bool(self.action_spacer_after.get()),
            "new_row_before": bool(self.action_new_row_before.get()),
            "new_row_after": bool(self.action_new_row_after.get()),
            "spacer_row_before": bool(self.action_spacer_row_before.get()),
            "spacer_row_after": bool(self.action_spacer_row_after.get()),
        }

    def _store_actions_defaults(self) -> None:
        actions_tab = self.data.setdefault("actions_tab", {})
        actions_tab["disable_actions_by_default"] = bool(self.disable_actions_by_default.get())
        actions_tab["show_flight_setup"] = bool(self.show_flight_setup.get())
        actions_tab["show_fill_targets"] = bool(self.show_fill_targets.get())
        actions_tab["fill_targets_require_actions_enabled"] = bool(
            self.fill_targets_require_actions_enabled.get()
        )
