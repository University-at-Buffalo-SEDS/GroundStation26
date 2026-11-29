"""Style/colour parsing, formatter editors and widget form fields."""
import json
import sys
from pathlib import Path

import tkinter as tk
from tkinter import colorchooser, filedialog, messagebox, ttk

from layout_gui_common import *  # noqa: F401,F403


class WidgetFormsMixin:
    def _style_dict(self, mapping: list[tuple[str, ttk.Entry]]) -> dict | None:
        result = {
            key: entry.get().strip()
            for key, entry in mapping
            if entry.get().strip()
        }
        return result or None

    def _format_color_triplet(self, colors: dict | None) -> str:
        if not isinstance(colors, dict):
            return ""
        bg = str(colors.get("bg", "")).strip()
        border = str(colors.get("border", "")).strip()
        fg = str(colors.get("fg", "")).strip()
        if not any([bg, border, fg]):
            return ""
        return f"{bg},{border},{fg}"

    def _format_valve_labels(self, labels: list[dict]) -> str:
        parts = []
        for item in labels:
            if not isinstance(item, dict):
                continue
            t = str(item.get("true_label", "")).strip()
            f = str(item.get("false_label", "")).strip()
            u = str(item.get("unknown_label", "")).strip()
            parts.append(",".join([t, f, u]))
        return " | ".join(parts)

    def _parse_valve_labels(self, text: str) -> list[dict]:
        entries = []
        for chunk in text.split("|"):
            chunk = chunk.strip()
            if not chunk:
                continue
            parts = [p.strip() for p in chunk.split(",")]
            if len(parts) < 2:
                continue
            true_label = parts[0] or "Open"
            false_label = parts[1] or "Closed"
            unknown_label = parts[2] if len(parts) > 2 and parts[2] else None
            item = {"true_label": true_label, "false_label": false_label}
            if unknown_label:
                item["unknown_label"] = unknown_label
            entries.append(item)
        return entries

    def _parse_color_triplet(self, text: str) -> dict | None:
        parts = [p.strip() for p in text.split(",") if p.strip()]
        if len(parts) != 3:
            return None
        return {"bg": parts[0], "border": parts[1], "fg": parts[2]}

    def _parse_valve_colors(self) -> dict | None:
        open_c = self._parse_color_triplet(self.widget_valve_open.get())
        closed_c = self._parse_color_triplet(self.widget_valve_closed.get())
        unknown_c = self._parse_color_triplet(self.widget_valve_unknown.get())
        if not any([open_c, closed_c, unknown_c]):
            return None
        result: dict = {}
        if open_c:
            result["open"] = open_c
        if closed_c:
            result["closed"] = closed_c
        if unknown_c:
            result["unknown"] = unknown_c
        return result

    def _boolean_labels_for_valves(self) -> dict | None:
        true_label = self.widget_valve_true.get().strip()
        false_label = self.widget_valve_false.get().strip()
        unknown_label = self.widget_valve_unknown_text.get().strip()
        if not true_label and not false_label and not unknown_label:
            return None
        if not true_label:
            true_label = "Open"
        if not false_label:
            false_label = "Closed"
        result = {"true_label": true_label, "false_label": false_label}
        if unknown_label:
            result["unknown_label"] = unknown_label
        return result

    def _boolean_labels_from_form(self) -> dict | None:
        if not self.data_is_valve.get():
            return None
        true_label = self.data_bool_true.get().strip()
        false_label = self.data_bool_false.get().strip()
        unknown_label = self.data_bool_unknown.get().strip()
        if not true_label and not false_label and not unknown_label:
            return None
        if not true_label:
            true_label = "True"
        if not false_label:
            false_label = "False"
        result = {"true_label": true_label, "false_label": false_label}
        if unknown_label:
            result["unknown_label"] = unknown_label
        return result

    def _channel_labels_from_form(self) -> list[dict] | None:
        if not self.data_is_valve.get():
            return None
        labels = self._parse_valve_labels(self.data_bool_per_channel.get())
        return labels or None

    def _data_subtab_boolean_labels_from_form(self) -> dict | None:
        if not self.data_subtab_has_labels.get():
            return None
        true_label = self.data_subtab_bool_true.get().strip()
        false_label = self.data_subtab_bool_false.get().strip()
        unknown_label = self.data_subtab_bool_unknown.get().strip()
        if not true_label and not false_label and not unknown_label:
            return None
        if not true_label:
            true_label = "True"
        if not false_label:
            false_label = "False"
        result = {"true_label": true_label, "false_label": false_label}
        if unknown_label:
            result["unknown_label"] = unknown_label
        return result

    def _data_subtab_channel_labels_from_form(self) -> list[dict] | None:
        if not self.data_subtab_has_labels.get():
            return None
        labels = self._parse_valve_labels(self.data_subtab_bool_per_channel.get())
        return labels or None

    def _sync_data_formatter_channels(self) -> None:
        channels = self._clean_channels(self._split_list(self.data_channels.get()))
        existing = list(self._data_channel_formatters)
        self._data_channel_formatters = []
        for idx, _channel in enumerate(channels):
            self._data_channel_formatters.append(existing[idx] if idx < len(existing) else None)
        self.data_formatter_channels.delete(0, tk.END)
        for idx, channel in enumerate(channels):
            formatter = self._data_channel_formatters[idx] or {}
            kind = str(formatter.get("kind", "")).strip()
            label = f"{channel} [{kind}]" if kind else channel
            self.data_formatter_channels.insert(tk.END, label)
        self._clear_data_formatter_editor()

    def _load_data_formatter_editor(self, formatter: dict | None) -> None:
        formatter = formatter or {}
        self.data_formatter_kind.set(str(formatter.get("kind", "")).strip())
        self.data_formatter_precision.delete(0, tk.END)
        if formatter.get("precision") is not None:
            self.data_formatter_precision.insert(0, str(formatter.get("precision")))
        self.data_formatter_prefix.delete(0, tk.END)
        self.data_formatter_prefix.insert(0, formatter.get("prefix", "") or "")
        self.data_formatter_suffix.delete(0, tk.END)
        self.data_formatter_suffix.insert(0, formatter.get("suffix", "") or "")

    def _clear_data_formatter_editor(self) -> None:
        self._data_formatter_selected_idx = None
        self.data_formatter_kind.set("")
        self.data_formatter_precision.delete(0, tk.END)
        self.data_formatter_prefix.delete(0, tk.END)
        self.data_formatter_suffix.delete(0, tk.END)
        if hasattr(self, "data_formatter_channels"):
            self.data_formatter_channels.selection_clear(0, tk.END)

    def _data_formatter_from_form(self) -> dict | None:
        formatter: dict[str, object] = {}
        kind = self.data_formatter_kind.get().strip()
        if kind:
            formatter["kind"] = kind
        precision_raw = self.data_formatter_precision.get().strip()
        if precision_raw:
            try:
                formatter["precision"] = int(precision_raw)
            except ValueError:
                pass
        prefix = self.data_formatter_prefix.get().strip()
        if prefix:
            formatter["prefix"] = prefix
        suffix = self.data_formatter_suffix.get().strip()
        if suffix:
            formatter["suffix"] = suffix
        return formatter or None

    def _on_data_formatter_select(self) -> None:
        if self._suspend_events:
            return
        idx = self._selected_index(self.data_formatter_channels)
        if idx is None or idx >= len(self._data_channel_formatters):
            self._clear_data_formatter_editor()
            return
        self._data_formatter_selected_idx = idx
        self._load_data_formatter_editor(self._data_channel_formatters[idx])

    def _apply_data_formatter(self) -> None:
        idx = self._selected_index(self.data_formatter_channels)
        if idx is None or idx >= len(self._data_channel_formatters):
            messagebox.showwarning("Channel formatter", "Select a channel first.")
            return
        self._data_channel_formatters[idx] = self._data_formatter_from_form()
        self._sync_data_formatter_channels()
        self._with_suspended_events(lambda: self.data_formatter_channels.selection_set(idx))
        self._data_formatter_selected_idx = idx
        self._load_data_formatter_editor(self._data_channel_formatters[idx])

    def _clear_data_formatter(self) -> None:
        idx = self._selected_index(self.data_formatter_channels)
        if idx is None or idx >= len(self._data_channel_formatters):
            self._clear_data_formatter_editor()
            return
        self._data_channel_formatters[idx] = None
        self._sync_data_formatter_channels()

    def _sync_data_subtab_formatter_channels(self) -> None:
        channels = self._clean_channels(self._split_list(self.data_subtab_channels.get()))
        existing = list(self._data_subtab_channel_formatters)
        self._data_subtab_channel_formatters = []
        for idx, _channel in enumerate(channels):
            self._data_subtab_channel_formatters.append(existing[idx] if idx < len(existing) else None)
        self.data_subtab_formatter_channels.delete(0, tk.END)
        for idx, channel in enumerate(channels):
            formatter = self._data_subtab_channel_formatters[idx] or {}
            kind = str(formatter.get("kind", "")).strip()
            label = f"{channel} [{kind}]" if kind else channel
            self.data_subtab_formatter_channels.insert(tk.END, label)
        self._clear_data_subtab_formatter_editor()

    def _load_data_subtab_formatter_editor(self, formatter: dict | None) -> None:
        formatter = formatter or {}
        self.data_subtab_formatter_kind.set(str(formatter.get("kind", "")).strip())
        self.data_subtab_formatter_precision.delete(0, tk.END)
        if formatter.get("precision") is not None:
            self.data_subtab_formatter_precision.insert(0, str(formatter.get("precision")))
        self.data_subtab_formatter_prefix.delete(0, tk.END)
        self.data_subtab_formatter_prefix.insert(0, formatter.get("prefix", "") or "")
        self.data_subtab_formatter_suffix.delete(0, tk.END)
        self.data_subtab_formatter_suffix.insert(0, formatter.get("suffix", "") or "")

    def _clear_data_subtab_formatter_editor(self) -> None:
        self._data_subtab_formatter_selected_idx = None
        self.data_subtab_formatter_kind.set("")
        self.data_subtab_formatter_precision.delete(0, tk.END)
        self.data_subtab_formatter_prefix.delete(0, tk.END)
        self.data_subtab_formatter_suffix.delete(0, tk.END)
        if hasattr(self, "data_subtab_formatter_channels"):
            self.data_subtab_formatter_channels.selection_clear(0, tk.END)

    def _data_subtab_formatter_from_form(self) -> dict | None:
        formatter: dict[str, object] = {}
        kind = self.data_subtab_formatter_kind.get().strip()
        if kind:
            formatter["kind"] = kind
        precision_raw = self.data_subtab_formatter_precision.get().strip()
        if precision_raw:
            try:
                formatter["precision"] = int(precision_raw)
            except ValueError:
                pass
        prefix = self.data_subtab_formatter_prefix.get().strip()
        if prefix:
            formatter["prefix"] = prefix
        suffix = self.data_subtab_formatter_suffix.get().strip()
        if suffix:
            formatter["suffix"] = suffix
        return formatter or None

    def _on_data_subtab_formatter_select(self) -> None:
        if self._suspend_events:
            return
        idx = self._selected_index(self.data_subtab_formatter_channels)
        if idx is None or idx >= len(self._data_subtab_channel_formatters):
            self._clear_data_subtab_formatter_editor()
            return
        self._data_subtab_formatter_selected_idx = idx
        self._load_data_subtab_formatter_editor(self._data_subtab_channel_formatters[idx])

    def _apply_data_subtab_formatter(self) -> None:
        idx = self._selected_index(self.data_subtab_formatter_channels)
        if idx is None or idx >= len(self._data_subtab_channel_formatters):
            messagebox.showwarning("Subtab channel formatter", "Select a channel first.")
            return
        self._data_subtab_channel_formatters[idx] = self._data_subtab_formatter_from_form()
        self._sync_data_subtab_formatter_channels()
        self._with_suspended_events(lambda: self.data_subtab_formatter_channels.selection_set(idx))
        self._data_subtab_formatter_selected_idx = idx
        self._load_data_subtab_formatter_editor(self._data_subtab_channel_formatters[idx])

    def _clear_data_subtab_formatter(self) -> None:
        idx = self._selected_index(self.data_subtab_formatter_channels)
        if idx is None or idx >= len(self._data_subtab_channel_formatters):
            self._clear_data_subtab_formatter_editor()
            return
        self._data_subtab_channel_formatters[idx] = None
        self._sync_data_subtab_formatter_channels()

    def _sync_data_bool_fields(self) -> None:
        enabled = bool(self.data_is_valve.get())
        state = "normal" if enabled else "disabled"
        for entry in (self.data_bool_true, self.data_bool_false, self.data_bool_unknown):
            entry.configure(state=state)
        self.data_bool_per_channel.configure(state=state)
        if not enabled:
            self.data_bool_true.delete(0, tk.END)
            self.data_bool_false.delete(0, tk.END)
            self.data_bool_unknown.delete(0, tk.END)
            self.data_bool_per_channel.delete(0, tk.END)
            self.data_bool_true_label.grid_remove()
            self.data_bool_false_label.grid_remove()
            self.data_bool_unknown_label.grid_remove()
            self.data_bool_true.grid_remove()
            self.data_bool_false.grid_remove()
            self.data_bool_unknown.grid_remove()
            self.data_bool_per_channel_label.grid_remove()
            self.data_bool_per_channel_hint.grid_remove()
            self.data_bool_per_channel.grid_remove()
        else:
            self.data_bool_true_label.grid()
            self.data_bool_false_label.grid()
            self.data_bool_unknown_label.grid()
            self.data_bool_true.grid()
            self.data_bool_false.grid()
            self.data_bool_unknown.grid()
            self.data_bool_per_channel_label.grid()
            self.data_bool_per_channel.grid()
            self.data_bool_per_channel_hint.grid()

    def _sync_data_subtab_bool_fields(self) -> None:
        enabled = bool(self.data_subtab_has_labels.get())
        state = "normal" if enabled else "disabled"
        for entry in (
                self.data_subtab_bool_true,
                self.data_subtab_bool_false,
                self.data_subtab_bool_unknown,
        ):
            entry.configure(state=state)
        self.data_subtab_bool_per_channel.configure(state=state)
        if not enabled:
            self.data_subtab_bool_true.delete(0, tk.END)
            self.data_subtab_bool_false.delete(0, tk.END)
            self.data_subtab_bool_unknown.delete(0, tk.END)
            self.data_subtab_bool_per_channel.delete(0, tk.END)
            self.data_subtab_bool_true_label.grid_remove()
            self.data_subtab_bool_false_label.grid_remove()
            self.data_subtab_bool_unknown_label.grid_remove()
            self.data_subtab_bool_true.grid_remove()
            self.data_subtab_bool_false.grid_remove()
            self.data_subtab_bool_unknown.grid_remove()
            self.data_subtab_bool_per_channel_label.grid_remove()
            self.data_subtab_bool_per_channel_hint.grid_remove()
            self.data_subtab_bool_per_channel.grid_remove()
        else:
            self.data_subtab_bool_true_label.grid()
            self.data_subtab_bool_false_label.grid()
            self.data_subtab_bool_unknown_label.grid()
            self.data_subtab_bool_true.grid()
            self.data_subtab_bool_false.grid()
            self.data_subtab_bool_unknown.grid()
            self.data_subtab_bool_per_channel_label.grid()
            self.data_subtab_bool_per_channel.grid()
            self.data_subtab_bool_per_channel_hint.grid()

    def _parse_items(self, text: str) -> list[dict]:
        items: list[dict] = []
        for part in text.split(","):
            part = part.strip()
            if not part:
                continue
            if ":" not in part:
                continue
            label, idx = part.split(":", 1)
            label = label.strip()
            try:
                idx_val = int(idx.strip())
            except ValueError:
                continue
            items.append({"label": label, "index": idx_val})
        return items

    def _widget_from_form(self) -> dict:
        kind = self.widget_kind.get()
        widget = {"kind": kind}
        if kind in ("summary", "chart") and self.widget_data_type.get().strip():
            widget["data_type"] = self.widget_data_type.get().strip()
        if kind == "chart" and self.widget_chart_title.get().strip():
            widget["chart_title"] = self.widget_chart_title.get().strip()
        if kind == "chart" and self.widget_width.get().strip():
            try:
                widget["width"] = float(self.widget_width.get().strip())
            except ValueError:
                pass
        if kind == "chart" and self.widget_height.get().strip():
            try:
                widget["height"] = float(self.widget_height.get().strip())
            except ValueError:
                pass
        if self.widget_full_width.get():
            widget["full_width"] = True
        if self.widget_width_fraction.get().strip():
            try:
                widget["width_fraction"] = float(self.widget_width_fraction.get().strip())
            except ValueError:
                pass
        if kind == "chart":
            if self._chart_series_selected_idx is not None and self._chart_series_selected_idx < len(
                    self._chart_series):
                item = self._chart_series_from_form()
                if item is not None:
                    self._chart_series[self._chart_series_selected_idx] = item
            if self._chart_series:
                widget["chart_series"] = list(self._chart_series)
        if kind == "summary":
            if self._summary_item_selected_idx is not None and self._summary_item_selected_idx < len(
                    self._summary_items):
                item = self._summary_item_from_form()
                if item is not None:
                    self._summary_items[self._summary_item_selected_idx] = item
            if self._summary_items:
                widget["items"] = list(self._summary_items)
            summary_style = self._style_dict(
                [
                    ("background", self.summary_bg),
                    ("border", self.summary_border),
                    ("label_color", self.summary_label_color),
                    ("value_color", self.summary_value_color),
                ]
            )
            if summary_style:
                widget["summary_style"] = summary_style
        if kind == "valve_state":
            valves = self._parse_items(self.widget_valves.get())
            if valves:
                widget["valves"] = valves
            valve_colors = self._parse_valve_colors()
            if valve_colors:
                widget["valve_colors"] = valve_colors
        valve_labels = self._boolean_labels_for_valves()
        if valve_labels:
            widget["boolean_labels"] = valve_labels
        valve_labels_list = self._parse_valve_labels(self.widget_valve_labels.get())
        if valve_labels_list:
            widget["valve_labels"] = valve_labels_list
        if kind == "actions" and getattr(self, "_widget_actions_selected_cmds", None):
            widget["actions"] = list(self._widget_actions_selected_cmds)
        return widget

    def _sync_widget_fields(self) -> None:
        kind = self.widget_kind.get()
        enable_data_type = kind in ("summary", "chart")
        enable_chart = kind == "chart"
        enable_actions = kind == "actions"
        show_valves = kind == "valve_state"
        show_summary = kind == "summary"

        self._set_entry_state(self.widget_data_type, enable_data_type)
        self._set_entry_state(self.widget_chart_title, enable_chart)
        self._set_entry_state(self.widget_width, enable_chart)
        self._set_entry_state(self.widget_height, enable_chart)
        self._set_entry_state(self.widget_width_fraction, enable_chart)
        self._set_widget_field_visibility(kind)
        self._set_valve_widget_visibility(show_valves)
        self._set_summary_widget_visibility(show_summary)
        if enable_chart:
            self.chart_series_frame.grid()
        else:
            self.chart_series_frame.grid_remove()
        self._set_listbox_state(self.widget_actions_available, enable_actions)
        self._set_listbox_state(self.widget_actions_selected, enable_actions)
        for btn in self.widget_actions_buttons:
            btn.configure(state="normal" if enable_actions else "disabled")
        self._set_actions_widget_visibility(enable_actions)
        if enable_actions:
            if self._state_widget_selected_idx is None:
                self._refresh_widget_actions([])
            elif self.widget_actions_available.size() == 0:
                self._refresh_widget_actions(self._widget_actions_selected_cmds)

    def _set_entry_state(self, entry: ttk.Entry, enabled: bool) -> None:
        entry.configure(state="normal" if enabled else "disabled")

    def _set_listbox_state(self, listbox: tk.Listbox, enabled: bool) -> None:
        listbox.configure(state="normal" if enabled else "disabled")

    def _set_widget_field_visibility(self, kind: str) -> None:
        show_data_type = kind in ("summary", "chart")
        show_chart = kind == "chart"

        self._set_widget_field_group(self.widget_data_type_label, self.widget_data_type, show_data_type)
        self._set_widget_field_group(self.widget_chart_title_label, self.widget_chart_title, show_chart)
        self._set_widget_field_group(self.widget_width_label, self.widget_width, show_chart)
        self._set_widget_field_group(self.widget_height_label, self.widget_height, show_chart)
        self._set_widget_field_group(self.widget_width_fraction_label, self.widget_width_fraction, show_chart)

    def _set_widget_field_group(self, label: ttk.Label, entry: ttk.Entry, show: bool) -> None:
        if show:
            label.grid()
            entry.grid()
        else:
            label.grid_remove()
            entry.grid_remove()

    def _set_valve_widget_visibility(self, show: bool) -> None:
        fields = [
            (self.widget_valves_label, self.widget_valves),
            (self.widget_valve_true_label, self.widget_valve_true),
            (self.widget_valve_false_label, self.widget_valve_false),
            (self.widget_valve_unknown_label_text, self.widget_valve_unknown_text),
            (self.widget_valve_open_label, self.widget_valve_open),
            (self.widget_valve_closed_label, self.widget_valve_closed),
            (self.widget_valve_unknown_label, self.widget_valve_unknown),
            (self.widget_valve_labels_label, self.widget_valve_labels),
        ]
        for label, entry in fields:
            if show:
                label.grid()
                entry.grid()
            else:
                label.grid_remove()
                entry.grid_remove()
        if show:
            self.widget_valve_open_btns.grid()
            self.widget_valve_closed_btns.grid()
            self.widget_valve_unknown_btns.grid()
        else:
            self.widget_valve_open_btns.grid_remove()
            self.widget_valve_closed_btns.grid_remove()
            self.widget_valve_unknown_btns.grid_remove()

    def _set_summary_widget_visibility(self, show: bool) -> None:
        if show:
            self.summary_style_frame.grid()
            self.summary_items_frame.grid()
        else:
            self.summary_style_frame.grid_remove()
            self.summary_items_frame.grid_remove()

    def _clear_widget_form(self) -> None:
        self._state_widget_selected_idx = None
        self.widget_kind.set("summary")
        self.widget_data_type.delete(0, tk.END)
        self.widget_chart_title.delete(0, tk.END)
        self.widget_width.delete(0, tk.END)
        self.widget_height.delete(0, tk.END)
        self.widget_full_width.set(False)
        self.widget_width_fraction.delete(0, tk.END)
        self._chart_series = []
        self._refresh_chart_series_list()
        self._clear_chart_series_editor()
        self._summary_items = []
        self._refresh_summary_item_list()
        self._clear_summary_item_editor()
        self.summary_bg.delete(0, tk.END)
        self.summary_border.delete(0, tk.END)
        self.summary_label_color.delete(0, tk.END)
        self.summary_value_color.delete(0, tk.END)
        self.widget_valves.delete(0, tk.END)
        self.widget_valve_true.delete(0, tk.END)
        self.widget_valve_false.delete(0, tk.END)
        self.widget_valve_unknown_text.delete(0, tk.END)
        self.widget_valve_open.delete(0, tk.END)
        self.widget_valve_closed.delete(0, tk.END)
        self.widget_valve_unknown.delete(0, tk.END)
        self.widget_valve_labels.delete(0, tk.END)
        self._widget_actions_selected_cmds = []
        self._refresh_widget_actions([])
        self._set_actions_widget_visibility(False)
        self._set_valve_widget_visibility(False)
        self._set_summary_widget_visibility(False)
        self.chart_series_frame.grid_remove()

    def _set_actions_widget_visibility(self, visible: bool) -> None:
        if visible:
            for label in self.widget_actions_labels:
                label.grid()
            for lst in self.widget_actions_lists:
                lst.grid()
            self.widget_actions_buttons_row.grid()
        else:
            for label in self.widget_actions_labels:
                label.grid_remove()
            for lst in self.widget_actions_lists:
                lst.grid_remove()
            self.widget_actions_buttons_row.grid_remove()

    def _add_valve_color_buttons(self, parent: ttk.Frame, entry: ttk.Entry) -> None:
        ttk.Button(
            parent,
            text="Bg",
            command=lambda: self._pick_valve_color(entry, 0),
        ).pack(side=tk.LEFT, padx=2)
        ttk.Button(
            parent,
            text="Bd",
            command=lambda: self._pick_valve_color(entry, 1),
        ).pack(side=tk.LEFT, padx=2)
        ttk.Button(
            parent,
            text="Fg",
            command=lambda: self._pick_valve_color(entry, 2),
        ).pack(side=tk.LEFT, padx=2)

    def _pick_valve_color(self, entry: ttk.Entry, index: int) -> None:
        initial = entry.get().strip()
        parts = [p.strip() for p in initial.split(",")]
        while len(parts) < 3:
            parts.append("")
        _, hex_color = colorchooser.askcolor(color=parts[index] or None, parent=self)
        if not hex_color:
            return
        parts[index] = hex_color
        entry.delete(0, tk.END)
        entry.insert(0, ",".join(parts))

    def _move_list_item(self, items: list, listbox: tk.Listbox, delta: int) -> None:
        idx = self._selected_index(listbox)
        if idx is None:
            return
        new_idx = idx + delta
        if new_idx < 0 or new_idx >= len(items):
            return
        items[idx], items[new_idx] = items[new_idx], items[idx]
        self._refresh_lists()
        listbox.selection_set(new_idx)
