"""Form helpers, fill-target file handling, load/save and dashboard tab actions."""
import json
import sys
from pathlib import Path

import tkinter as tk
from tkinter import colorchooser, filedialog, messagebox, ttk

from layout_gui_common import *  # noqa: F401,F403


class HelpersMixin:
    # ------------------------
    # Helpers
    # ------------------------
    def _entry(
            self, parent: ttk.Frame, label: str, row: int, col: int = 0, col_span: int = 1
    ) -> tk.Entry:
        ttk.Label(parent, text=label).grid(row=row, column=col, sticky="w")
        entry = ttk.Entry(parent)
        entry.grid(row=row, column=col + 1, columnspan=col_span, sticky="ew", padx=6, pady=3)
        parent.columnconfigure(col + 1, weight=1)
        return entry

    def _color_entry(self, parent: ttk.Frame, label: str, row: int) -> ttk.Entry:
        ttk.Label(parent, text=label).grid(row=row, column=0, sticky="w")
        entry = ttk.Entry(parent)
        entry.grid(row=row, column=1, sticky="ew", padx=6, pady=3)
        ttk.Button(parent, text="Pick", command=lambda: self._pick_color(entry)).grid(
            row=row, column=2, sticky="w", padx=(0, 6)
        )
        parent.columnconfigure(1, weight=1)
        return entry

    def _color_entry_at(self, parent: ttk.Frame, label: str, row: int, col: int) -> ttk.Entry:
        ttk.Label(parent, text=label).grid(row=row, column=col, sticky="w")
        entry = ttk.Entry(parent)
        entry.grid(row=row, column=col + 1, sticky="ew", padx=6, pady=3)
        ttk.Button(parent, text="Pick", command=lambda: self._pick_color(entry)).grid(
            row=row, column=col + 2, sticky="w", padx=(0, 6)
        )
        parent.columnconfigure(col + 1, weight=1)
        return entry

    def _pick_color(self, entry: ttk.Entry) -> None:
        initial = entry.get().strip() or None
        _, hex_color = colorchooser.askcolor(color=initial, parent=self)
        if hex_color:
            entry.delete(0, tk.END)
            entry.insert(0, hex_color)

    def _refresh_lists(self) -> None:
        self._with_suspended_events(self._refresh_lists_inner)

    def _refresh_lists_inner(self) -> None:
        if hasattr(self, "main_tabs_list"):
            self.main_tabs_list.delete(0, tk.END)
            for tab_id in self.data.get("main_tabs", []):
                self.main_tabs_list.insert(tk.END, tab_id)
            self._load_main_tabs_form()

        self.data_list.delete(0, tk.END)
        for t in self.data["data_tab"]["tabs"]:
            self.data_list.insert(tk.END, t.get("label") or t.get("id") or "tab")
        if hasattr(self, "data_sender_split_types"):
            split_types = self.data.get("data_tab", {}).get("sender_split_data_types", [])
            self.data_sender_split_types.delete(0, tk.END)
            self.data_sender_split_types.insert(0, ", ".join(split_types))

        self.conn_list.delete(0, tk.END)
        for s in self.data["connection_tab"]["sections"]:
            self.conn_list.insert(tk.END, f'{s.get("kind")} - {s.get("title", "")}')

        self.actions_list.delete(0, tk.END)
        for a in self.data["actions_tab"]["actions"]:
            self.actions_list.insert(tk.END, a.get("label", "action"))
        if hasattr(self, "disable_actions_by_default"):
            actions_tab = self.data.get("actions_tab", {})
            self.disable_actions_by_default.set(
                bool(
                    actions_tab.get("disable_actions_by_default", False)
                )
            )
            self.show_flight_setup.set(bool(actions_tab.get("show_flight_setup", True)))
            self.show_fill_targets.set(bool(actions_tab.get("show_fill_targets", True)))
            self.fill_targets_require_actions_enabled.set(
                bool(actions_tab.get("fill_targets_require_actions_enabled", True))
            )

        self.state_entry_list.delete(0, tk.END)
        for entry in self.data["state_tab"]["states"]:
            states = ", ".join(entry.get("states", []))
            self.state_entry_list.insert(tk.END, states or "state entry")

        if hasattr(self, "battery_list"):
            self.battery_list.delete(0, tk.END)
            for source in self.data.get("battery", {}).get("sources", []):
                label = source.get("label") or source.get("id") or "battery source"
                self.battery_list.insert(tk.END, label)

        self.section_list.delete(0, tk.END)
        self.widget_list.delete(0, tk.END)

        if hasattr(self, "nitrogen_target_mass"):
            self._load_fill_targets_form()

    def _load_fill_targets_file(self) -> None:
        if self.fill_targets_path.exists():
            raw = self.fill_targets_path.read_text(encoding="utf-8")
            self.fill_targets_data = json.loads(raw)
        else:
            self.fill_targets_data = default_fill_targets()
        if hasattr(self, "fill_targets_status"):
            self.fill_targets_status.set(f"Fill target path: {self.fill_targets_path}")
        self._load_fill_targets_form()

    def _load_fill_targets_form(self) -> None:
        targets = self.fill_targets_data or default_fill_targets()
        nitrogen = targets.get("nitrogen", {})
        nitrous = targets.get("nitrous", {})
        for entry, value in (
                (self.nitrogen_target_mass, nitrogen.get("target_mass_kg", 10.0)),
                (self.nitrogen_target_pressure, nitrogen.get("target_pressure_psi", 120.0)),
                (self.nitrous_target_mass, nitrous.get("target_mass_kg", 10.0)),
                (self.nitrous_target_pressure, nitrous.get("target_pressure_psi", 745.0)),
        ):
            entry.delete(0, tk.END)
            entry.insert(0, str(value))

    def _commit_fill_targets_form(self) -> None:
        def number(entry: ttk.Entry, label: str, minimum: float) -> float:
            try:
                value = float(entry.get().strip())
            except ValueError as exc:
                raise ValueError(f"{label} must be a number") from exc
            if value < minimum:
                raise ValueError(f"{label} must be at least {minimum:g}")
            return value

        self.fill_targets_data = {
            "version": int(self.fill_targets_data.get("version", 1) or 1),
            "nitrogen": {
                "target_mass_kg": number(self.nitrogen_target_mass, "Nitrogen target mass", 0.01),
                "target_pressure_psi": number(
                    self.nitrogen_target_pressure,
                    "Nitrogen target pressure",
                    0.0,
                ),
            },
            "nitrous": {
                "target_mass_kg": number(self.nitrous_target_mass, "Nitrous target mass", 0.01),
                "target_pressure_psi": number(
                    self.nitrous_target_pressure,
                    "Nitrous target pressure",
                    0.0,
                ),
            },
        }

    def _save_fill_targets_file(self) -> bool:
        try:
            self._commit_fill_targets_form()
        except ValueError as exc:
            messagebox.showerror("Fill target error", str(exc))
            return False
        self.fill_targets_path.parent.mkdir(parents=True, exist_ok=True)
        self.fill_targets_path.write_text(
            json.dumps(self.fill_targets_data, indent=2) + "\n",
            encoding="utf-8",
        )
        if hasattr(self, "fill_targets_status"):
            self.fill_targets_status.set(f"Fill target path: {self.fill_targets_path}")
        return True

    # ------------------------
    # Load/save
    # ------------------------
    def load(self) -> None:
        if self.path.exists():
            raw = self.path.read_text(encoding="utf-8")
            self.data = json.loads(raw)
        else:
            self.data = default_layout()
        self._load_fill_targets_file()
        self._ensure_layout_shape()

        self.layout_preset_var.set(self._preset_name_for_path(self.path))
        self.status.set(f"Layout path: {self.path}")
        self._refresh_lists()
        if hasattr(self, "network_title"):
            self._load_network_tab()

    def save(self) -> None:
        self._commit_current_tab()
        if not self._save_fill_targets_file():
            return
        errors = validate_layout(self.data)
        if errors:
            messagebox.showerror("Validation errors", "\n".join(errors))
            return
        self.path.parent.mkdir(parents=True, exist_ok=True)
        self.path.write_text(json.dumps(self.data, indent=2) + "\n", encoding="utf-8")
        self.status.set(f"Layout path: {self.path}")

    def save_as(self) -> None:
        filename = filedialog.asksaveasfilename(
            title="Save layout as",
            defaultextension=".json",
            filetypes=[("JSON files", "*.json")],
        )
        if not filename:
            return
        self.path = Path(filename)
        self.layout_preset_var.set(self._preset_name_for_path(self.path))
        self.save()

    def validate(self) -> None:
        self._commit_current_tab()
        errors = validate_layout(self.data)
        if errors:
            messagebox.showerror("Validation errors", "\n".join(errors))
        else:
            messagebox.showinfo("Validation", "Layout JSON looks good.")

    # ------------------------
    # Dashboard tab actions
    # ------------------------
    def _on_main_tab_select(self) -> None:
        if self._suspend_events:
            return
        self._main_tabs_selected_idx = self._selected_index(self.main_tabs_list)

    def _add_main_tab_item(self) -> None:
        self.data.setdefault("main_tabs", []).append(self.main_tab_choice.get())
        self._refresh_lists()

    def _remove_main_tab_item(self) -> None:
        idx = self._selected_index(self.main_tabs_list)
        if idx is None:
            return
        self.data["main_tabs"].pop(idx)
        self._refresh_lists()

    def _move_main_tab_item(self, delta: int) -> None:
        self._move_list_item(self.data["main_tabs"], self.main_tabs_list, delta)
