"""Data tab actions: subtabs, chart groups and summary items."""
import json
import sys
from pathlib import Path

import tkinter as tk
from tkinter import colorchooser, filedialog, messagebox, ttk

from layout_gui_common import *  # noqa: F401,F403


class DataActionsMixin:
    # ------------------------
    # Data tab actions
    # ------------------------
    def _load_data_item(self) -> None:
        idx = self._selected_index(self.data_list)
        if idx is None:
            return
        self._data_selected_idx = idx
        item = self.data["data_tab"]["tabs"][idx]
        self.data_id.delete(0, tk.END)
        self.data_id.insert(0, item.get("id", ""))
        self.data_label.delete(0, tk.END)
        self.data_label.insert(0, item.get("label", ""))
        self.data_channels.delete(0, tk.END)
        channels = self._clean_channels(item.get("channels", []))
        self.data_channels.insert(0, ", ".join(channels))
        chart = item.get("chart", {})
        self.data_chart.set(chart.get("enabled", True))
        self.data_bool_true.delete(0, tk.END)
        self.data_bool_false.delete(0, tk.END)
        self.data_bool_unknown.delete(0, tk.END)
        labels = item.get("boolean_labels", {}) or {}
        channel_labels = item.get("channel_boolean_labels", []) or []
        channel_formatters = item.get("channel_formatters", []) or []
        self.data_is_valve.set(bool(labels) or bool(channel_labels))
        self._sync_data_bool_fields()
        self.data_bool_true.insert(0, labels.get("true_label", ""))
        self.data_bool_false.insert(0, labels.get("false_label", ""))
        self.data_bool_unknown.insert(0, labels.get("unknown_label", ""))
        self.data_bool_per_channel.delete(0, tk.END)
        self.data_bool_per_channel.insert(0, self._format_valve_labels(channel_labels))
        self._data_channel_formatters = [dict(fmt) if isinstance(fmt, dict) else None for fmt in channel_formatters]
        self._sync_data_formatter_channels()
        self._data_subtab_selected_idx = None
        self._refresh_data_subtab_list()
        self._refresh_data_chart_group_list()
        self._refresh_data_summary_item_list()
        self._clear_data_subtab_editor()
        self._clear_data_chart_group_editor()
        self._clear_data_summary_item_editor()

    def _add_data_item(self) -> None:
        item = {
            "id": self.data_id.get().strip(),
            "label": self.data_label.get().strip(),
            "channels": self._clean_channels(self._split_list(self.data_channels.get())),
            "chart": {"enabled": bool(self.data_chart.get())},
        }
        labels = self._boolean_labels_from_form()
        if labels:
            item["boolean_labels"] = labels
        channel_labels = self._channel_labels_from_form()
        if channel_labels:
            item["channel_boolean_labels"] = channel_labels
        self._sync_data_formatter_channels()
        channel_formatters = [fmt for fmt in self._data_channel_formatters if fmt]
        if channel_formatters:
            item["channel_formatters"] = [
                self._data_channel_formatters[i] or {}
                for i in range(len(self._data_channel_formatters))
            ]
        self.data["data_tab"]["tabs"].append(item)
        self._refresh_lists()

    def _remove_data_item(self) -> None:
        idx = self._selected_index(self.data_list)
        if idx is None:
            return
        self.data["data_tab"]["tabs"].pop(idx)
        self._refresh_lists()

    def _move_data_item(self, delta: int) -> None:
        self._move_list_item(self.data["data_tab"]["tabs"], self.data_list, delta)

    def _current_data_tab(self) -> dict | None:
        idx = self._data_selected_idx
        tabs = self.data.get("data_tab", {}).get("tabs", [])
        if idx is None or idx >= len(tabs):
            return None
        return tabs[idx]

    def _current_data_subtabs(self) -> list[dict]:
        tab = self._current_data_tab()
        if tab is None:
            return []
        return tab.setdefault("subtabs", [])

    def _current_data_subtab(self) -> dict | None:
        subtabs = self._current_data_subtabs()
        idx = self._data_subtab_selected_idx
        if idx is None or idx >= len(subtabs):
            return None
        return subtabs[idx]

    def _data_chart_group_target(self) -> dict | None:
        return self._current_data_subtab() or self._current_data_tab()

    def _data_summary_items_target(self) -> dict | None:
        return self._current_data_subtab()

    def _data_subtab_label(self, item: dict) -> str:
        return item.get("label") or item.get("id") or item.get("data_type") or "subtab"

    def _data_chart_group_label(self, item: dict) -> str:
        title = str(item.get("title", "")).strip()
        channels = ",".join(str(v) for v in item.get("channels", []) or [])
        scale_mode = str(item.get("scale_mode", "")).strip()
        parts = [part for part in (title or channels, scale_mode) if part]
        return " | ".join(parts) if parts else "chart group"

    def _data_summary_item_label_text(self, item: dict) -> str:
        label = str(item.get("label", "")).strip()
        data_type = str(item.get("data_type", "")).strip()
        index = item.get("index")
        base = label or data_type or "summary item"
        if data_type and index is not None:
            return f"{base} [{data_type}:{index}]"
        return base

    def _refresh_data_subtab_list(self) -> None:
        self.data_subtabs_list.delete(0, tk.END)
        for item in self._current_data_subtabs():
            self.data_subtabs_list.insert(tk.END, self._data_subtab_label(item))

    def _refresh_data_chart_group_list(self) -> None:
        self.data_chart_groups_list.delete(0, tk.END)
        target = self._data_chart_group_target()
        scope = self._current_data_subtab()
        self.data_chart_group_scope.set(
            f"Editing {'subtab' if scope is not None else 'tab'} chart groups"
        )
        for item in (target.get("chart_groups", []) if target else []):
            self.data_chart_groups_list.insert(tk.END, self._data_chart_group_label(item))

    def _refresh_data_summary_item_list(self) -> None:
        self.data_summary_items_list.delete(0, tk.END)
        target = self._data_summary_items_target()
        self.data_summary_item_scope.set(
            f"Editing subtab summary items"
            if target is not None
            else "Select a subtab to edit summary items"
        )
        for item in (target.get("summary_items", []) if target else []):
            self.data_summary_items_list.insert(tk.END, self._data_summary_item_label_text(item))

    def _subtab_from_form(self) -> dict:
        item: dict[str, object] = {
            "id": self.data_subtab_id.get().strip(),
            "label": self.data_subtab_label.get().strip(),
            "chart": {"enabled": bool(self.data_subtab_chart.get())},
        }
        data_type = self.data_subtab_data_type.get().strip()
        if data_type:
            item["data_type"] = data_type
        sender_id = self.data_subtab_sender_id.get().strip()
        if sender_id:
            item["sender_id"] = sender_id
        channels = self._clean_channels(self._split_list(self.data_subtab_channels.get()))
        if channels:
            item["channels"] = channels
        existing = self._current_data_subtab() or {}
        labels = self._data_subtab_boolean_labels_from_form()
        if labels:
            item["boolean_labels"] = labels
        channel_labels = self._data_subtab_channel_labels_from_form()
        if channel_labels:
            item["channel_boolean_labels"] = channel_labels
        self._sync_data_subtab_formatter_channels()
        if any(self._data_subtab_channel_formatters):
            item["channel_formatters"] = [
                formatter or {} for formatter in self._data_subtab_channel_formatters
            ]
        for key in ("chart_groups", "summary_items"):
            if key in existing and key not in item:
                item[key] = existing[key]
        return item

    def _load_data_subtab(self, item: dict) -> None:
        self.data_subtab_id.delete(0, tk.END)
        self.data_subtab_id.insert(0, item.get("id", "") or "")
        self.data_subtab_label.delete(0, tk.END)
        self.data_subtab_label.insert(0, item.get("label", "") or "")
        self.data_subtab_data_type.delete(0, tk.END)
        self.data_subtab_data_type.insert(0, item.get("data_type", "") or "")
        self.data_subtab_sender_id.delete(0, tk.END)
        self.data_subtab_sender_id.insert(0, item.get("sender_id", "") or "")
        self.data_subtab_channels.delete(0, tk.END)
        self.data_subtab_channels.insert(0, ", ".join(self._clean_channels(item.get("channels", []) or [])))
        self.data_subtab_chart.set(bool((item.get("chart", {}) or {}).get("enabled", True)))
        labels = item.get("boolean_labels", {}) or {}
        channel_labels = item.get("channel_boolean_labels", []) or []
        channel_formatters = item.get("channel_formatters", []) or []
        self.data_subtab_has_labels.set(bool(labels) or bool(channel_labels))
        self._sync_data_subtab_bool_fields()
        self.data_subtab_bool_true.delete(0, tk.END)
        self.data_subtab_bool_true.insert(0, labels.get("true_label", "") or "")
        self.data_subtab_bool_false.delete(0, tk.END)
        self.data_subtab_bool_false.insert(0, labels.get("false_label", "") or "")
        self.data_subtab_bool_unknown.delete(0, tk.END)
        self.data_subtab_bool_unknown.insert(0, labels.get("unknown_label", "") or "")
        self.data_subtab_bool_per_channel.delete(0, tk.END)
        self.data_subtab_bool_per_channel.insert(0, self._format_valve_labels(channel_labels))
        self._data_subtab_channel_formatters = [
            dict(fmt) if isinstance(fmt, dict) else None for fmt in channel_formatters
        ]
        self._sync_data_subtab_formatter_channels()

    def _clear_data_subtab_editor(self) -> None:
        self._data_subtab_selected_idx = None
        for entry in (
                self.data_subtab_id,
                self.data_subtab_label,
                self.data_subtab_data_type,
                self.data_subtab_sender_id,
                self.data_subtab_channels,
                self.data_subtab_bool_true,
                self.data_subtab_bool_false,
                self.data_subtab_bool_unknown,
                self.data_subtab_bool_per_channel,
        ):
            entry.delete(0, tk.END)
        self.data_subtab_chart.set(True)
        self.data_subtab_has_labels.set(False)
        self._sync_data_subtab_bool_fields()
        self._data_subtab_channel_formatters = []
        self._sync_data_subtab_formatter_channels()
        self.data_subtabs_list.selection_clear(0, tk.END)

    def _commit_current_data_subtab(self) -> None:
        subtabs = self._current_data_subtabs()
        idx = self._data_subtab_selected_idx
        if idx is None or idx >= len(subtabs):
            return
        subtabs[idx] = self._subtab_from_form()

    def _on_data_subtab_select(self) -> None:
        if self._suspend_events:
            return
        self._commit_current_data_subtab()
        idx = self._selected_index(self.data_subtabs_list)
        self._data_subtab_selected_idx = idx
        if idx is None:
            self._clear_data_subtab_editor()
        else:
            subtabs = self._current_data_subtabs()
            if idx < len(subtabs):
                self._load_data_subtab(subtabs[idx])
        self._data_chart_group_selected_idx = None
        self._data_summary_item_selected_idx = None
        self._refresh_data_chart_group_list()
        self._refresh_data_summary_item_list()
        self._clear_data_chart_group_editor()
        self._clear_data_summary_item_editor()

    def _add_data_subtab(self) -> None:
        subtabs = self._current_data_subtabs()
        subtabs.append(self._subtab_from_form())
        self._refresh_data_subtab_list()
        idx = len(subtabs) - 1
        self._with_suspended_events(lambda: self.data_subtabs_list.selection_set(idx))
        self._data_subtab_selected_idx = idx
        self._load_data_subtab(subtabs[idx])
        self._refresh_data_chart_group_list()
        self._refresh_data_summary_item_list()

    def _update_data_subtab(self) -> None:
        subtabs = self._current_data_subtabs()
        idx = self._selected_index(self.data_subtabs_list)
        if idx is None or idx >= len(subtabs):
            messagebox.showwarning("Subtab", "Select a subtab first.")
            return
        subtabs[idx] = self._subtab_from_form()
        self._refresh_data_subtab_list()
        self._with_suspended_events(lambda: self.data_subtabs_list.selection_set(idx))
        self._data_subtab_selected_idx = idx
        self._load_data_subtab(subtabs[idx])

    def _remove_data_subtab(self) -> None:
        subtabs = self._current_data_subtabs()
        idx = self._selected_index(self.data_subtabs_list)
        if idx is None or idx >= len(subtabs):
            return
        subtabs.pop(idx)
        if not subtabs:
            self._current_data_tab().pop("subtabs", None)
        self._refresh_data_subtab_list()
        self._clear_data_subtab_editor()
        self._refresh_data_chart_group_list()
        self._refresh_data_summary_item_list()

    def _move_data_subtab(self, delta: int) -> None:
        subtabs = self._current_data_subtabs()
        idx = self._selected_index(self.data_subtabs_list)
        if idx is None:
            return
        new_idx = idx + delta
        if new_idx < 0 or new_idx >= len(subtabs):
            return
        subtabs[idx], subtabs[new_idx] = subtabs[new_idx], subtabs[idx]
        self._refresh_data_subtab_list()
        self._with_suspended_events(lambda: self.data_subtabs_list.selection_set(new_idx))
        self._data_subtab_selected_idx = new_idx
        self._load_data_subtab(subtabs[new_idx])

    def _data_chart_group_from_form(self) -> dict | None:
        channels_raw = self._split_list(self.data_chart_group_channels.get())
        channels: list[int] = []
        for value in channels_raw:
            try:
                channels.append(int(value))
            except ValueError:
                continue
        if not channels:
            return None
        item: dict[str, object] = {"channels": channels}
        title = self.data_chart_group_title.get().strip()
        if title:
            item["title"] = title
        data_type = self.data_chart_group_data_type.get().strip()
        if data_type:
            item["data_type"] = data_type
        sender_id = self.data_chart_group_sender_id.get().strip()
        if sender_id:
            item["sender_id"] = sender_id
        labels = self._clean_channels(self._split_list(self.data_chart_group_labels.get()))
        if labels:
            item["labels"] = labels
        scale_mode = self.data_chart_group_scale_mode.get().strip()
        if scale_mode:
            item["scale_mode"] = scale_mode
        return item

    def _load_data_chart_group(self, item: dict) -> None:
        self.data_chart_group_title.delete(0, tk.END)
        self.data_chart_group_title.insert(0, item.get("title", "") or "")
        self.data_chart_group_data_type.delete(0, tk.END)
        self.data_chart_group_data_type.insert(0, item.get("data_type", "") or "")
        self.data_chart_group_sender_id.delete(0, tk.END)
        self.data_chart_group_sender_id.insert(0, item.get("sender_id", "") or "")
        self.data_chart_group_labels.delete(0, tk.END)
        self.data_chart_group_labels.insert(0, ", ".join(self._clean_channels(item.get("labels", []) or [])))
        self.data_chart_group_channels.delete(0, tk.END)
        self.data_chart_group_channels.insert(0, ", ".join(str(v) for v in item.get("channels", []) or []))
        self.data_chart_group_scale_mode.set(str(item.get("scale_mode", "")).strip())

    def _clear_data_chart_group_editor(self) -> None:
        self._data_chart_group_selected_idx = None
        for entry in (
                self.data_chart_group_title,
                self.data_chart_group_data_type,
                self.data_chart_group_sender_id,
                self.data_chart_group_labels,
                self.data_chart_group_channels,
        ):
            entry.delete(0, tk.END)
        self.data_chart_group_scale_mode.set("")
        self.data_chart_groups_list.selection_clear(0, tk.END)

    def _commit_current_data_chart_group(self) -> None:
        target = self._data_chart_group_target()
        idx = self._data_chart_group_selected_idx
        if target is None or idx is None:
            return
        groups = target.setdefault("chart_groups", [])
        if idx >= len(groups):
            return
        item = self._data_chart_group_from_form()
        if item is not None:
            groups[idx] = item

    def _on_data_chart_group_select(self) -> None:
        if self._suspend_events:
            return
        self._commit_current_data_chart_group()
        idx = self._selected_index(self.data_chart_groups_list)
        self._data_chart_group_selected_idx = idx
        target = self._data_chart_group_target()
        groups = target.get("chart_groups", []) if target else []
        if idx is None or idx >= len(groups):
            self._clear_data_chart_group_editor()
            return
        self._load_data_chart_group(groups[idx])

    def _add_data_chart_group(self) -> None:
        target = self._data_chart_group_target()
        if target is None:
            return
        item = self._data_chart_group_from_form()
        if item is None:
            messagebox.showwarning("Chart group", "Enter at least one numeric channel index.")
            return
        groups = target.setdefault("chart_groups", [])
        groups.append(item)
        self._refresh_data_chart_group_list()
        idx = len(groups) - 1
        self._with_suspended_events(lambda: self.data_chart_groups_list.selection_set(idx))
        self._data_chart_group_selected_idx = idx
        self._load_data_chart_group(item)

    def _update_data_chart_group(self) -> None:
        target = self._data_chart_group_target()
        idx = self._selected_index(self.data_chart_groups_list)
        groups = target.get("chart_groups", []) if target else []
        if idx is None or idx >= len(groups):
            messagebox.showwarning("Chart group", "Select a chart group first.")
            return
        item = self._data_chart_group_from_form()
        if item is None:
            return
        groups[idx] = item
        self._refresh_data_chart_group_list()
        self._with_suspended_events(lambda: self.data_chart_groups_list.selection_set(idx))
        self._data_chart_group_selected_idx = idx
        self._load_data_chart_group(item)

    def _remove_data_chart_group(self) -> None:
        target = self._data_chart_group_target()
        idx = self._selected_index(self.data_chart_groups_list)
        groups = target.get("chart_groups", []) if target else []
        if idx is None or idx >= len(groups):
            return
        groups.pop(idx)
        if not groups and target is not None:
            target.pop("chart_groups", None)
        self._refresh_data_chart_group_list()
        self._clear_data_chart_group_editor()

    def _move_data_chart_group(self, delta: int) -> None:
        target = self._data_chart_group_target()
        if target is None:
            return
        groups = target.setdefault("chart_groups", [])
        idx = self._selected_index(self.data_chart_groups_list)
        if idx is None:
            return
        new_idx = idx + delta
        if new_idx < 0 or new_idx >= len(groups):
            return
        groups[idx], groups[new_idx] = groups[new_idx], groups[idx]
        self._refresh_data_chart_group_list()
        self._with_suspended_events(lambda: self.data_chart_groups_list.selection_set(new_idx))
        self._data_chart_group_selected_idx = new_idx
        self._load_data_chart_group(groups[new_idx])

    def _data_summary_item_from_form(self) -> dict | None:
        label = self.data_summary_item_label.get().strip()
        data_type = self.data_summary_item_data_type.get().strip()
        if not label or not data_type:
            return None
        try:
            index = int(self.data_summary_item_index.get().strip())
        except ValueError:
            return None
        item: dict[str, object] = {"label": label, "data_type": data_type, "index": index}
        sender_id = self.data_summary_item_sender_id.get().strip()
        if sender_id:
            item["sender_id"] = sender_id
        formatter = {}
        kind = self.data_summary_item_format_kind.get().strip()
        if kind:
            formatter["kind"] = kind
        precision_raw = self.data_summary_item_precision.get().strip()
        if precision_raw:
            try:
                formatter["precision"] = int(precision_raw)
            except ValueError:
                pass
        prefix = self.data_summary_item_prefix.get().strip()
        if prefix:
            formatter["prefix"] = prefix
        suffix = self.data_summary_item_suffix.get().strip()
        if suffix:
            formatter["suffix"] = suffix
        if formatter:
            item["formatter"] = formatter
        true_label = self.data_summary_item_true.get().strip()
        false_label = self.data_summary_item_false.get().strip()
        unknown_label = self.data_summary_item_unknown.get().strip()
        if true_label or false_label or unknown_label:
            labels = {
                "true_label": true_label or "True",
                "false_label": false_label or "False",
            }
            if unknown_label:
                labels["unknown_label"] = unknown_label
            item["boolean_labels"] = labels
        return item

    def _load_data_summary_item(self, item: dict) -> None:
        self.data_summary_item_label.delete(0, tk.END)
        self.data_summary_item_label.insert(0, item.get("label", "") or "")
        self.data_summary_item_data_type.delete(0, tk.END)
        self.data_summary_item_data_type.insert(0, item.get("data_type", "") or "")
        self.data_summary_item_index.delete(0, tk.END)
        self.data_summary_item_index.insert(0, str(item.get("index", "")))
        self.data_summary_item_sender_id.delete(0, tk.END)
        self.data_summary_item_sender_id.insert(0, item.get("sender_id", "") or "")
        boolean_labels = item.get("boolean_labels", {}) or {}
        self.data_summary_item_true.delete(0, tk.END)
        self.data_summary_item_true.insert(0, boolean_labels.get("true_label", "") or "")
        self.data_summary_item_false.delete(0, tk.END)
        self.data_summary_item_false.insert(0, boolean_labels.get("false_label", "") or "")
        self.data_summary_item_unknown.delete(0, tk.END)
        self.data_summary_item_unknown.insert(0, boolean_labels.get("unknown_label", "") or "")
        formatter = item.get("formatter", {}) or {}
        self.data_summary_item_format_kind.set(str(formatter.get("kind", "")).strip())
        self.data_summary_item_precision.delete(0, tk.END)
        if formatter.get("precision") is not None:
            self.data_summary_item_precision.insert(0, str(formatter.get("precision")))
        self.data_summary_item_prefix.delete(0, tk.END)
        self.data_summary_item_prefix.insert(0, formatter.get("prefix", "") or "")
        self.data_summary_item_suffix.delete(0, tk.END)
        self.data_summary_item_suffix.insert(0, formatter.get("suffix", "") or "")

    def _clear_data_summary_item_editor(self) -> None:
        self._data_summary_item_selected_idx = None
        for entry in (
                self.data_summary_item_label,
                self.data_summary_item_data_type,
                self.data_summary_item_index,
                self.data_summary_item_sender_id,
                self.data_summary_item_true,
                self.data_summary_item_false,
                self.data_summary_item_unknown,
                self.data_summary_item_precision,
                self.data_summary_item_prefix,
                self.data_summary_item_suffix,
        ):
            entry.delete(0, tk.END)
        self.data_summary_item_format_kind.set("")
        self.data_summary_items_list.selection_clear(0, tk.END)

    def _commit_current_data_summary_item(self) -> None:
        target = self._data_summary_items_target()
        idx = self._data_summary_item_selected_idx
        if target is None or idx is None:
            return
        items = target.setdefault("summary_items", [])
        if idx >= len(items):
            return
        item = self._data_summary_item_from_form()
        if item is not None:
            items[idx] = item

    def _on_data_summary_item_select(self) -> None:
        if self._suspend_events:
            return
        self._commit_current_data_summary_item()
        target = self._data_summary_items_target()
        items = target.get("summary_items", []) if target else []
        idx = self._selected_index(self.data_summary_items_list)
        self._data_summary_item_selected_idx = idx
        if idx is None or idx >= len(items):
            self._clear_data_summary_item_editor()
            return
        self._load_data_summary_item(items[idx])

    def _add_data_summary_item(self) -> None:
        target = self._data_summary_items_target()
        if target is None:
            messagebox.showwarning("Summary item", "Select a subtab first.")
            return
        item = self._data_summary_item_from_form()
        if item is None:
            messagebox.showwarning("Summary item", "Enter label, data type, and numeric index.")
            return
        items = target.setdefault("summary_items", [])
        items.append(item)
        self._refresh_data_summary_item_list()
        idx = len(items) - 1
        self._with_suspended_events(lambda: self.data_summary_items_list.selection_set(idx))
        self._data_summary_item_selected_idx = idx
        self._load_data_summary_item(item)

    def _update_data_summary_item(self) -> None:
        target = self._data_summary_items_target()
        items = target.get("summary_items", []) if target else []
        idx = self._selected_index(self.data_summary_items_list)
        if idx is None or idx >= len(items):
            messagebox.showwarning("Summary item", "Select a summary item first.")
            return
        item = self._data_summary_item_from_form()
        if item is None:
            return
        items[idx] = item
        self._refresh_data_summary_item_list()
        self._with_suspended_events(lambda: self.data_summary_items_list.selection_set(idx))
        self._data_summary_item_selected_idx = idx
        self._load_data_summary_item(item)

    def _remove_data_summary_item(self) -> None:
        target = self._data_summary_items_target()
        items = target.get("summary_items", []) if target else []
        idx = self._selected_index(self.data_summary_items_list)
        if idx is None or idx >= len(items):
            return
        items.pop(idx)
        if not items and target is not None:
            target.pop("summary_items", None)
        self._refresh_data_summary_item_list()
        self._clear_data_summary_item_editor()

    def _move_data_summary_item(self, delta: int) -> None:
        target = self._data_summary_items_target()
        if target is None:
            return
        items = target.setdefault("summary_items", [])
        idx = self._selected_index(self.data_summary_items_list)
        if idx is None:
            return
        new_idx = idx + delta
        if new_idx < 0 or new_idx >= len(items):
            return
        items[idx], items[new_idx] = items[new_idx], items[idx]
        self._refresh_data_summary_item_list()
        self._with_suspended_events(lambda: self.data_summary_items_list.selection_set(new_idx))
        self._data_summary_item_selected_idx = new_idx
        self._load_data_summary_item(items[new_idx])
