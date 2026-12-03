"""Selection helpers, widget actions, chart series and summary items."""
import json
import sys
from pathlib import Path

import tkinter as tk
from tkinter import colorchooser, filedialog, messagebox, ttk

from layout_gui_common import *  # noqa: F401,F403


class UtilityMixin:
    # ------------------------
    # Utility
    # ------------------------
    def _selected_index(self, listbox: tk.Listbox) -> int | None:
        sel = listbox.curselection()
        return sel[0] if sel else None

    def _ensure_state_entry_selected(self) -> int | None:
        idx = self._state_entry_selected_idx
        if idx is not None and idx < len(self.data["state_tab"]["states"]):
            return idx
        idx = self._selected_index(self.state_entry_list)
        if idx is not None:
            self._state_entry_selected_idx = idx
            return idx
        if self.state_entry_list.size() > 0:
            def _select_first() -> None:
                self.state_entry_list.selection_clear(0, tk.END)
                self.state_entry_list.selection_set(0)
                self.state_entry_list.activate(0)
                self.state_entry_list.see(0)

            self._with_suspended_events(_select_first)
            self._state_entry_selected_idx = 0
            self._load_state_entry()
            return 0
        return None

    def _ensure_section_selected(self, e_idx: int) -> int | None:
        sections = self.data["state_tab"]["states"][e_idx]["sections"]
        idx = self._state_section_selected_idx
        if idx is not None and idx < len(sections):
            return idx
        idx = self._selected_index(self.section_list)
        if idx is not None:
            self._state_section_selected_idx = idx
            return idx
        if self.section_list.size() > 0:
            def _select_first() -> None:
                self.section_list.selection_clear(0, tk.END)
                self.section_list.selection_set(0)
                self.section_list.activate(0)
                self.section_list.see(0)

            self._with_suspended_events(_select_first)
            self._state_section_selected_idx = 0
            self._load_section_for(e_idx, 0)
            return 0
        return None

    def _clear_section_form(self) -> None:
        self.section_title.delete(0, tk.END)
        self.section_value_layout.set("auto")
        self.section_bg.delete(0, tk.END)
        self.section_border.delete(0, tk.END)
        self.section_title_color.delete(0, tk.END)
        self._section_title_loaded = ""

    def _update_section_title_live(self) -> None:
        if self._suspend_events:
            return
        e_idx = self._state_entry_selected_idx
        if e_idx is None or e_idx >= len(self.data["state_tab"]["states"]):
            return
        s_idx = self._state_section_selected_idx
        if s_idx is None or s_idx >= len(self.data["state_tab"]["states"][e_idx]["sections"]):
            return
        title = self.section_title.get().strip()
        self.data["state_tab"]["states"][e_idx]["sections"][s_idx]["title"] = title
        self.data["state_tab"]["states"][e_idx]["sections"][s_idx]["value_layout"] = (
                self.section_value_layout.get() or "auto"
        )
        if s_idx < self.section_list.size():
            def _update() -> None:
                self.section_list.delete(s_idx)
                self.section_list.insert(s_idx, title or "Section")
                self.section_list.selection_set(s_idx)

            self._with_suspended_events(_update)

    def _widget_label(self, widget: dict) -> str:
        label = widget.get("kind", "widget")
        if widget.get("data_type"):
            label = f"{label} ({widget.get('data_type')})"
        elif widget.get("chart_series"):
            label = f"{label} (combined)"
        return label

    def _action_pairs(self) -> list[tuple[str, str]]:
        actions = self.data.get("actions_tab", {}).get("actions", [])
        pairs: list[tuple[str, str]] = []
        for action in actions:
            cmd = str(action.get("cmd", "")).strip()
            label = str(action.get("label", "")).strip() or cmd
            if cmd:
                pairs.append((label, cmd))
        return pairs

    def _refresh_widget_actions(self, selected_cmds: list[str]) -> None:
        self._widget_actions_available_cmds = []
        self._widget_actions_selected_cmds = []
        self.widget_actions_available.delete(0, tk.END)
        self.widget_actions_selected.delete(0, tk.END)

        pairs = self._action_pairs()
        for label, cmd in pairs:
            self._widget_actions_available_cmds.append(cmd)
            self.widget_actions_available.insert(tk.END, label)

        for cmd in selected_cmds or []:
            label = next((lbl for lbl, c in pairs if c == cmd), cmd)
            self._widget_actions_selected_cmds.append(cmd)
            self.widget_actions_selected.insert(tk.END, label)

    def _add_widget_actions(self) -> None:
        if self.widget_actions_available.cget("state") == "disabled":
            return
        selected = list(self.widget_actions_available.curselection())
        if not selected:
            return
        for idx in selected:
            cmd = self._widget_actions_available_cmds[idx]
            if cmd not in self._widget_actions_selected_cmds:
                self._widget_actions_selected_cmds.append(cmd)
                label = self.widget_actions_available.get(idx)
                self.widget_actions_selected.insert(tk.END, label)

    def _remove_widget_actions(self) -> None:
        if self.widget_actions_selected.cget("state") == "disabled":
            return
        selected = list(self.widget_actions_selected.curselection())
        if not selected:
            return
        for idx in reversed(selected):
            self.widget_actions_selected.delete(idx)
            self._widget_actions_selected_cmds.pop(idx)

    def _move_widget_action(self, delta: int) -> None:
        if self.widget_actions_selected.cget("state") == "disabled":
            return
        sel = self.widget_actions_selected.curselection()
        if not sel:
            return
        idx = sel[0]
        new_idx = idx + delta
        if new_idx < 0 or new_idx >= len(self._widget_actions_selected_cmds):
            return
        cmds = self._widget_actions_selected_cmds
        labels = list(self.widget_actions_selected.get(0, tk.END))
        cmds[idx], cmds[new_idx] = cmds[new_idx], cmds[idx]
        labels[idx], labels[new_idx] = labels[new_idx], labels[idx]
        self.widget_actions_selected.delete(0, tk.END)
        for label in labels:
            self.widget_actions_selected.insert(tk.END, label)
        self.widget_actions_selected.selection_set(new_idx)

    def _split_list(self, text: str) -> list[str]:
        return [s.strip() for s in text.split(",") if s.strip()]

    def _clean_channels(self, channels: list[str]) -> list[str]:
        return [c.strip() for c in channels if str(c).strip()]

    def _format_items(self, items: list[dict]) -> str:
        parts = []
        for item in items:
            label = item.get("label", "").strip()
            idx = item.get("index", "")
            if label:
                parts.append(f"{label}:{idx}")
        return ", ".join(parts)

    def _chart_series_label(self, item: dict) -> str:
        data_type = str(item.get("data_type", "")).strip() or "series"
        idx = item.get("index", "?")
        label = str(item.get("label", "")).strip()
        return f"{data_type}:{idx}" if not label else f"{data_type}:{idx} [{label}]"

    def _refresh_chart_series_list(self) -> None:
        self.chart_series_list.delete(0, tk.END)
        for item in self._chart_series:
            self.chart_series_list.insert(tk.END, self._chart_series_label(item))

    def _chart_series_from_form(self) -> dict | None:
        data_type = self.chart_series_data_type.get().strip()
        if not data_type:
            return None
        try:
            idx = int(self.chart_series_index.get().strip())
        except ValueError:
            return None
        item = {"data_type": data_type, "index": idx}
        label = self.chart_series_label.get().strip()
        if label:
            item["label"] = label
        return item

    def _load_chart_series_editor(self, item: dict) -> None:
        self.chart_series_data_type.delete(0, tk.END)
        self.chart_series_data_type.insert(0, item.get("data_type", ""))
        self.chart_series_index.delete(0, tk.END)
        self.chart_series_index.insert(0, str(item.get("index", "")))
        self.chart_series_label.delete(0, tk.END)
        self.chart_series_label.insert(0, item.get("label", "") or "")

    def _clear_chart_series_editor(self) -> None:
        self._chart_series_selected_idx = None
        self.chart_series_data_type.delete(0, tk.END)
        self.chart_series_index.delete(0, tk.END)
        self.chart_series_label.delete(0, tk.END)
        if hasattr(self, "chart_series_list"):
            self.chart_series_list.selection_clear(0, tk.END)

    def _on_chart_series_select(self) -> None:
        if self._suspend_events:
            return
        idx = self._selected_index(self.chart_series_list)
        if idx is None or idx >= len(self._chart_series):
            self._clear_chart_series_editor()
            return
        self._chart_series_selected_idx = idx
        self._load_chart_series_editor(self._chart_series[idx])

    def _add_chart_series(self) -> None:
        item = self._chart_series_from_form()
        if item is None:
            messagebox.showwarning("Chart series", "Enter a data type and valid index.")
            return
        self._chart_series.append(item)
        self._refresh_chart_series_list()
        idx = len(self._chart_series) - 1
        self._with_suspended_events(lambda: self.chart_series_list.selection_set(idx))
        self._chart_series_selected_idx = idx
        self._load_chart_series_editor(item)

    def _update_chart_series(self) -> None:
        idx = self._selected_index(self.chart_series_list)
        if idx is None or idx >= len(self._chart_series):
            messagebox.showwarning("Chart series", "Select a chart series first.")
            return
        item = self._chart_series_from_form()
        if item is None:
            messagebox.showwarning("Chart series", "Enter a data type and valid index.")
            return
        self._chart_series[idx] = item
        self._refresh_chart_series_list()
        self._with_suspended_events(lambda: self.chart_series_list.selection_set(idx))
        self._chart_series_selected_idx = idx

    def _remove_chart_series(self) -> None:
        idx = self._selected_index(self.chart_series_list)
        if idx is None or idx >= len(self._chart_series):
            return
        self._chart_series.pop(idx)
        self._refresh_chart_series_list()
        self._clear_chart_series_editor()

    def _move_chart_series(self, delta: int) -> None:
        idx = self._selected_index(self.chart_series_list)
        if idx is None:
            return
        new_idx = idx + delta
        if new_idx < 0 or new_idx >= len(self._chart_series):
            return
        self._chart_series[idx], self._chart_series[new_idx] = (
            self._chart_series[new_idx],
            self._chart_series[idx],
        )
        self._refresh_chart_series_list()
        self._with_suspended_events(lambda: self.chart_series_list.selection_set(new_idx))
        self._chart_series_selected_idx = new_idx
        self._load_chart_series_editor(self._chart_series[new_idx])

    def _summary_item_label(self, item: dict) -> str:
        label = str(item.get("label", "")).strip() or "item"
        idx = item.get("index", "?")
        formatter = item.get("formatter", {}) or {}
        fmt_kind = str(formatter.get("kind", "")).strip()
        prefix = str(formatter.get("prefix", "")).strip()
        suffix = str(formatter.get("suffix", "")).strip()
        extras = [part for part in (fmt_kind, prefix, suffix) if part]
        extra_text = f" [{' | '.join(extras)}]" if extras else ""
        return f"{label}:{idx}{extra_text}"

    def _refresh_summary_item_list(self) -> None:
        self.summary_item_list.delete(0, tk.END)
        for item in self._summary_items:
            self.summary_item_list.insert(tk.END, self._summary_item_label(item))

    def _summary_item_from_form(self) -> dict | None:
        label = self.summary_item_label.get().strip()
        if not label:
            return None
        try:
            idx = int(self.summary_item_index.get().strip())
        except ValueError:
            return None
        item = {"label": label, "index": idx}
        formatter: dict[str, object] = {}
        kind = self.summary_item_format_kind.get().strip()
        if kind:
            formatter["kind"] = kind
        precision_raw = self.summary_item_precision.get().strip()
        if precision_raw:
            try:
                formatter["precision"] = int(precision_raw)
            except ValueError:
                pass
        prefix = self.summary_item_prefix.get().strip()
        if prefix:
            formatter["prefix"] = prefix
        suffix = self.summary_item_suffix.get().strip()
        if suffix:
            formatter["suffix"] = suffix
        if formatter:
            item["formatter"] = formatter
        return item

    def _load_summary_item_editor(self, item: dict) -> None:
        self.summary_item_label.delete(0, tk.END)
        self.summary_item_label.insert(0, item.get("label", ""))
        self.summary_item_index.delete(0, tk.END)
        self.summary_item_index.insert(0, str(item.get("index", "")))
        formatter = item.get("formatter", {}) or {}
        self.summary_item_format_kind.set(str(formatter.get("kind", "")).strip())
        self.summary_item_precision.delete(0, tk.END)
        if formatter.get("precision") is not None:
            self.summary_item_precision.insert(0, str(formatter.get("precision")))
        self.summary_item_prefix.delete(0, tk.END)
        self.summary_item_prefix.insert(0, formatter.get("prefix", "") or "")
        self.summary_item_suffix.delete(0, tk.END)
        self.summary_item_suffix.insert(0, formatter.get("suffix", "") or "")

    def _clear_summary_item_editor(self) -> None:
        self._summary_item_selected_idx = None
        self.summary_item_label.delete(0, tk.END)
        self.summary_item_index.delete(0, tk.END)
        self.summary_item_format_kind.set("")
        self.summary_item_precision.delete(0, tk.END)
        self.summary_item_prefix.delete(0, tk.END)
        self.summary_item_suffix.delete(0, tk.END)
        if hasattr(self, "summary_item_list"):
            self.summary_item_list.selection_clear(0, tk.END)

    def _on_summary_item_select(self) -> None:
        if self._suspend_events:
            return
        idx = self._selected_index(self.summary_item_list)
        if (
                self._summary_item_selected_idx is not None
                and self._summary_item_selected_idx < len(self._summary_items)
        ):
            updated = self._summary_item_from_form()
            if updated is not None:
                self._summary_items[self._summary_item_selected_idx] = updated
                self._refresh_summary_item_list()
                if idx is not None and idx < len(self._summary_items):
                    self._with_suspended_events(lambda: self.summary_item_list.selection_set(idx))
        if idx is None or idx >= len(self._summary_items):
            self._clear_summary_item_editor()
            return
        self._summary_item_selected_idx = idx
        self._load_summary_item_editor(self._summary_items[idx])

    def _add_summary_item(self) -> None:
        item = self._summary_item_from_form()
        if item is None:
            messagebox.showwarning("Summary item", "Enter a label and valid index.")
            return
        self._summary_items.append(item)
        self._refresh_summary_item_list()
        idx = len(self._summary_items) - 1
        self._with_suspended_events(lambda: self.summary_item_list.selection_set(idx))
        self._summary_item_selected_idx = idx
        self._load_summary_item_editor(item)

    def _update_summary_item(self) -> None:
        idx = self._selected_index(self.summary_item_list)
        if idx is None or idx >= len(self._summary_items):
            messagebox.showwarning("Summary item", "Select a summary item first.")
            return
        item = self._summary_item_from_form()
        if item is None:
            messagebox.showwarning("Summary item", "Enter a label and valid index.")
            return
        self._summary_items[idx] = item
        self._refresh_summary_item_list()
        self._with_suspended_events(lambda: self.summary_item_list.selection_set(idx))
        self._summary_item_selected_idx = idx

    def _remove_summary_item(self) -> None:
        idx = self._selected_index(self.summary_item_list)
        if idx is None or idx >= len(self._summary_items):
            return
        self._summary_items.pop(idx)
        self._refresh_summary_item_list()
        self._clear_summary_item_editor()

    def _move_summary_item(self, delta: int) -> None:
        idx = self._selected_index(self.summary_item_list)
        if idx is None:
            return
        new_idx = idx + delta
        if new_idx < 0 or new_idx >= len(self._summary_items):
            return
        self._summary_items[idx], self._summary_items[new_idx] = (
            self._summary_items[new_idx],
            self._summary_items[idx],
        )
        self._refresh_summary_item_list()
        self._with_suspended_events(lambda: self.summary_item_list.selection_set(new_idx))
        self._summary_item_selected_idx = new_idx
        self._load_summary_item_editor(self._summary_items[new_idx])
