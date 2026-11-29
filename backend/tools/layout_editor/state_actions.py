"""State layout actions: entries, sections and widgets."""
import json
import sys
from pathlib import Path

import tkinter as tk
from tkinter import colorchooser, filedialog, messagebox, ttk

from layout_gui_common import *  # noqa: F401,F403


class StateActionsMixin:
    # ------------------------
    # State layout actions
    # ------------------------
    def _load_state_entry(self) -> None:
        idx = self._selected_index(self.state_entry_list)
        if idx is None:
            return
        entry = self.data["state_tab"]["states"][idx]
        self._state_entry_selected_idx = idx
        self._state_section_selected_idx = None
        self._state_widget_selected_idx = None
        self.state_states.delete(0, tk.END)
        self.state_states.insert(0, ", ".join(entry.get("states", [])))
        self.section_list.delete(0, tk.END)
        for s in entry.get("sections", []):
            self.section_list.insert(tk.END, s.get("title", "Section"))
        self.widget_list.delete(0, tk.END)
        if entry.get("sections"):
            def _select_first() -> None:
                self.section_list.selection_clear(0, tk.END)
                self.section_list.selection_set(0)
                self.section_list.activate(0)
                self.section_list.see(0)
                self._load_section_for(idx, 0)

            self._with_suspended_events(_select_first)
        else:
            self._clear_section_form()
            self._clear_widget_form()

    def _load_section_from_selection(self) -> None:
        s_idx = self._selected_index(self.section_list)
        e_idx = self._state_entry_selected_idx
        if e_idx is None:
            e_idx = self._selected_index(self.state_entry_list)
        if e_idx is None or s_idx is None:
            self._clear_widget_form()
            return
        self._load_section_for(e_idx, s_idx)

    def _load_section_for(self, e_idx: int, s_idx: int) -> None:
        section = self.data["state_tab"]["states"][e_idx]["sections"][s_idx]
        self._state_section_selected_idx = s_idx
        self._state_widget_selected_idx = None
        self.section_title.delete(0, tk.END)
        self.section_title.insert(0, section.get("title", ""))
        self._section_title_loaded = section.get("title", "")
        self.section_value_layout.set(section.get("value_layout", "auto") or "auto")
        section_style = section.get("style", {}) or {}
        self.section_bg.delete(0, tk.END)
        self.section_bg.insert(0, section_style.get("background", "") or "")
        self.section_border.delete(0, tk.END)
        self.section_border.insert(0, section_style.get("border", "") or "")
        self.section_title_color.delete(0, tk.END)
        self.section_title_color.insert(0, section_style.get("title_color", "") or "")
        self.widget_list.delete(0, tk.END)
        widgets = section.get("widgets", [])
        if not isinstance(widgets, list):
            widgets = []
            section["widgets"] = widgets
        for w in widgets:
            self.widget_list.insert(tk.END, self._widget_label(w))
        self._clear_widget_form()

    def _load_widget_from_selection(self) -> None:
        e_idx = self._state_entry_selected_idx
        s_idx = self._state_section_selected_idx
        w_idx = self._selected_index(self.widget_list)
        if None in (e_idx, s_idx, w_idx):
            self._clear_widget_form()
            return
        self._load_widget_for(e_idx, s_idx, w_idx)

    def _load_widget_for(self, e_idx: int, s_idx: int, w_idx: int) -> None:
        widget = self.data["state_tab"]["states"][e_idx]["sections"][s_idx]["widgets"][w_idx]
        self._state_widget_selected_idx = w_idx
        self.widget_kind.set(widget.get("kind", "summary"))
        self.widget_data_type.delete(0, tk.END)
        self.widget_data_type.insert(0, widget.get("data_type", ""))
        self.widget_chart_title.delete(0, tk.END)
        self.widget_chart_title.insert(0, widget.get("chart_title", ""))
        self.widget_width.delete(0, tk.END)
        self.widget_width.insert(0, str(widget.get("width", "")))
        self.widget_height.delete(0, tk.END)
        self.widget_height.insert(0, str(widget.get("height", "")))
        self.widget_full_width.set(bool(widget.get("full_width", False)))
        self.widget_width_fraction.delete(0, tk.END)
        self.widget_width_fraction.insert(0, str(widget.get("width_fraction", "")))
        self._chart_series = [dict(item) for item in widget.get("chart_series", []) or []]
        self._refresh_chart_series_list()
        self._clear_chart_series_editor()
        self._summary_items = [dict(item) for item in widget.get("items", []) or []]
        self._refresh_summary_item_list()
        self._clear_summary_item_editor()
        self.widget_valves.delete(0, tk.END)
        self.widget_valves.insert(0, self._format_items(widget.get("valves", [])))
        summary_style = widget.get("summary_style", {}) or {}
        self.summary_bg.delete(0, tk.END)
        self.summary_bg.insert(0, summary_style.get("background", "") or "")
        self.summary_border.delete(0, tk.END)
        self.summary_border.insert(0, summary_style.get("border", "") or "")
        self.summary_label_color.delete(0, tk.END)
        self.summary_label_color.insert(0, summary_style.get("label_color", "") or "")
        self.summary_value_color.delete(0, tk.END)
        self.summary_value_color.insert(0, summary_style.get("value_color", "") or "")
        self.widget_valve_true.delete(0, tk.END)
        self.widget_valve_false.delete(0, tk.END)
        self.widget_valve_unknown_text.delete(0, tk.END)
        bool_labels = widget.get("boolean_labels", {}) or {}
        self.widget_valve_true.insert(0, bool_labels.get("true_label", ""))
        self.widget_valve_false.insert(0, bool_labels.get("false_label", ""))
        self.widget_valve_unknown_text.insert(0, bool_labels.get("unknown_label", ""))
        self.widget_valve_open.delete(0, tk.END)
        self.widget_valve_open.insert(0, self._format_color_triplet(widget.get("valve_colors", {}).get("open")))
        self.widget_valve_closed.delete(0, tk.END)
        self.widget_valve_closed.insert(0, self._format_color_triplet(widget.get("valve_colors", {}).get("closed")))
        self.widget_valve_unknown.delete(0, tk.END)
        self.widget_valve_unknown.insert(0, self._format_color_triplet(widget.get("valve_colors", {}).get("unknown")))
        self.widget_valve_labels.delete(0, tk.END)
        self.widget_valve_labels.insert(0, self._format_valve_labels(widget.get("valve_labels", [])))
        self._refresh_widget_actions(widget.get("actions", []))
        self._set_actions_widget_visibility(widget.get("kind") == "actions")
        self._sync_widget_fields()

    def _add_state_entry(self) -> None:
        entry = {"states": self._split_list(self.state_states.get()), "sections": []}
        self.data["state_tab"]["states"].append(entry)
        self._refresh_lists()
        new_idx = len(self.data["state_tab"]["states"]) - 1
        if new_idx >= 0:
            self._with_suspended_events(lambda: self.state_entry_list.selection_set(new_idx))
            self._state_entry_selected_idx = new_idx
            self._load_state_entry()

    def _remove_state_entry(self) -> None:
        idx = self._selected_index(self.state_entry_list)
        if idx is None:
            return
        self.data["state_tab"]["states"].pop(idx)
        self._refresh_lists()

    def _move_state_entry(self, delta: int) -> None:
        self._move_list_item(self.data["state_tab"]["states"], self.state_entry_list, delta)

    def _add_section(self) -> None:
        e_idx = self._ensure_state_entry_selected()
        if e_idx is None:
            messagebox.showwarning("Selection required", "Create a state entry first.")
            return
        s_idx = self._state_section_selected_idx
        sections = self.data["state_tab"]["states"][e_idx]["sections"]
        if s_idx is not None and s_idx < len(sections):
            sections[s_idx]["title"] = self._section_title_loaded or ""
            if s_idx < self.section_list.size():
                def _restore_title() -> None:
                    self.section_list.delete(s_idx)
                    self.section_list.insert(s_idx, self._section_title_loaded or "Section")
                    self.section_list.selection_set(s_idx)

                self._with_suspended_events(_restore_title)
        section = {
            "title": self.section_title.get().strip(),
            "widgets": [],
            "value_layout": self.section_value_layout.get() or "auto",
        }
        style = self._style_dict(
            [
                ("background", self.section_bg),
                ("border", self.section_border),
                ("title_color", self.section_title_color),
            ]
        )
        if style:
            section["style"] = style
        sections.append(section)
        new_idx = len(sections) - 1
        if new_idx >= 0:
            def _select_new() -> None:
                self.section_list.insert(tk.END, section.get("title") or "Section")
                self.section_list.selection_clear(0, tk.END)
                self.section_list.selection_set(new_idx)
                self.section_list.activate(new_idx)
                self.section_list.see(new_idx)

            self._with_suspended_events(_select_new)
            self._state_section_selected_idx = new_idx
            self._load_section_for(e_idx, new_idx)

    def _remove_section(self) -> None:
        e_idx = self._state_entry_selected_idx
        s_idx = self._selected_index(self.section_list)
        if None in (e_idx, s_idx):
            messagebox.showwarning("Selection required", "Select a state entry and section first.")
            return
        self.data["state_tab"]["states"][e_idx]["sections"].pop(s_idx)
        if s_idx < self.section_list.size():
            self.section_list.delete(s_idx)
        self._state_section_selected_idx = None
        if self.section_list.size() > 0:
            next_idx = min(s_idx, self.section_list.size() - 1)

            def _select_next() -> None:
                self.section_list.selection_set(next_idx)
                self.section_list.activate(next_idx)
                self.section_list.see(next_idx)

            self._with_suspended_events(_select_next)
            self._state_section_selected_idx = next_idx
            self._load_section_for(e_idx, next_idx)
        else:
            self._clear_section_form()
            self._clear_widget_form()

    def _move_section(self, delta: int) -> None:
        e_idx = self._state_entry_selected_idx
        s_idx = self._selected_index(self.section_list)
        if e_idx is None or s_idx is None:
            return
        sections = self.data["state_tab"]["states"][e_idx]["sections"]
        new_idx = s_idx + delta
        if new_idx < 0 or new_idx >= len(sections):
            return
        sections[s_idx], sections[new_idx] = sections[new_idx], sections[s_idx]
        self._load_state_entry()
        self._with_suspended_events(lambda: self.section_list.selection_set(new_idx))
        self._load_section_for(e_idx, new_idx)

    def _add_widget(self) -> None:
        e_idx = self._ensure_state_entry_selected()
        if e_idx is None:
            messagebox.showwarning("Selection required", "Create a state entry first.")
            return
        sections = self.data["state_tab"]["states"][e_idx]["sections"]
        s_idx = self._state_section_selected_idx
        if s_idx is None or s_idx >= len(sections):
            section = {
                "title": self.section_title.get().strip() or "Section",
                "widgets": [],
                "value_layout": self.section_value_layout.get() or "auto",
            }
            style = self._style_dict(
                [
                    ("background", self.section_bg),
                    ("border", self.section_border),
                    ("title_color", self.section_title_color),
                ]
            )
            if style:
                section["style"] = style
            sections.append(section)
            s_idx = len(sections) - 1
            self._with_suspended_events(lambda: self.section_list.selection_set(s_idx))
            self._state_section_selected_idx = s_idx
            self._load_section_for(e_idx, s_idx)
        widget = self._widget_from_form()
        sections[s_idx]["widgets"].append(widget)
        w_idx = len(sections[s_idx]["widgets"]) - 1
        self._load_section_for(e_idx, s_idx)
        if w_idx >= 0:
            def _select_new() -> None:
                self.widget_list.selection_clear(0, tk.END)
                self.widget_list.selection_set(w_idx)
                self.widget_list.activate(w_idx)
                self.widget_list.see(w_idx)

            self._with_suspended_events(_select_new)
            self._load_widget_for(e_idx, s_idx, w_idx)

    def _remove_widget(self) -> None:
        e_idx = self._state_entry_selected_idx
        s_idx = self._state_section_selected_idx
        w_idx = self._selected_index(self.widget_list)
        if None in (e_idx, s_idx, w_idx):
            messagebox.showwarning(
                "Selection required", "Select a state entry, section, and widget first."
            )
            return
        self.data["state_tab"]["states"][e_idx]["sections"][s_idx]["widgets"].pop(w_idx)
        self._load_section_for(e_idx, s_idx)

    def _move_widget(self, delta: int) -> None:
        e_idx = self._state_entry_selected_idx
        s_idx = self._state_section_selected_idx
        w_idx = self._selected_index(self.widget_list)
        if None in (e_idx, s_idx, w_idx):
            return
        widgets = self.data["state_tab"]["states"][e_idx]["sections"][s_idx]["widgets"]
        new_idx = w_idx + delta
        if new_idx < 0 or new_idx >= len(widgets):
            return
        widgets[w_idx], widgets[new_idx] = widgets[new_idx], widgets[w_idx]
        self._load_section_for(e_idx, s_idx)
        self._with_suspended_events(lambda: self.widget_list.selection_set(new_idx))
        self._load_widget_for(e_idx, s_idx, new_idx)
