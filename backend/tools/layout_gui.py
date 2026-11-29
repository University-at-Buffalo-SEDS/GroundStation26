#!/usr/bin/env python3
import argparse
import json
import sys
from pathlib import Path

try:
    import tkinter as tk
    from tkinter import colorchooser, filedialog, messagebox, ttk
except ImportError:
    print(
        "Error: Tkinter is not available in this Python environment.\n"
        "On macOS, install a Python build that includes Tk support (e.g., python.org).",
        file=sys.stderr,
    )
    sys.exit(1)

from layout_gui_common import *  # noqa: F401,F403
from layout_editor.tab_builders import TabBuildersMixin
from layout_editor.state_battery_tabs import StateBatteryTabsMixin
from layout_editor.helpers import HelpersMixin
from layout_editor.data_actions import DataActionsMixin
from layout_editor.list_actions import ListActionsMixin
from layout_editor.state_actions import StateActionsMixin
from layout_editor.utility import UtilityMixin
from layout_editor.widget_forms import WidgetFormsMixin
from layout_editor.auto_commit import AutoCommitMixin


class LayoutEditor(
    TabBuildersMixin,
    StateBatteryTabsMixin,
    HelpersMixin,
    DataActionsMixin,
    ListActionsMixin,
    StateActionsMixin,
    UtilityMixin,
    WidgetFormsMixin,
    AutoCommitMixin,
    tk.Tk,
):
    def __init__(self, initial_path: Path | None = None) -> None:
        super().__init__()
        self.title("GS26 Layout Editor")
        self.geometry("1100x720")

        self.layout_presets = known_layout_paths()
        self.path = initial_path or default_layout_path()
        self.fill_targets_path = default_fill_targets_path()
        self.data = default_layout()
        self.fill_targets_data = default_fill_targets()

        toolbar = tk.Frame(self)
        toolbar.pack(fill=tk.X, padx=8, pady=8)

        tk.Button(toolbar, text="Load", command=self.load).pack(side=tk.LEFT, padx=4)
        tk.Button(toolbar, text="Save", command=self.save).pack(side=tk.LEFT, padx=4)
        tk.Button(toolbar, text="Save As", command=self.save_as).pack(side=tk.LEFT, padx=4)
        tk.Button(toolbar, text="Validate", command=self.validate).pack(side=tk.LEFT, padx=4)
        ttk.Label(toolbar, text="Preset").pack(side=tk.LEFT, padx=(16, 4))
        self.layout_preset_var = tk.StringVar(value=self._preset_name_for_path(self.path))
        preset_choices = [*self.layout_presets.keys(), "custom"]
        ttk.OptionMenu(
            toolbar,
            self.layout_preset_var,
            self.layout_preset_var.get(),
            *preset_choices,
            command=self._switch_layout_preset,
        ).pack(side=tk.LEFT, padx=4)
        tk.Button(toolbar, text="Browse Layout…", command=self._browse_layout).pack(side=tk.LEFT, padx=4)

        self.status = tk.StringVar(value=f"Layout path: {self.path}")
        tk.Label(self, textvariable=self.status, anchor="w").pack(fill=tk.X, padx=8)

        self.notebook = ttk.Notebook(self)
        self.notebook.pack(fill=tk.BOTH, expand=True, padx=8, pady=8)

        self.main_tabs_frame = ttk.Frame(self.notebook)
        self.data_tab_frame = ttk.Frame(self.notebook)
        self.connection_tab_frame = ttk.Frame(self.notebook)
        self.network_tab_frame = ttk.Frame(self.notebook)
        self.actions_tab_frame = ttk.Frame(self.notebook)
        self.fill_targets_tab_frame = ttk.Frame(self.notebook)
        self.state_tab_frame = ttk.Frame(self.notebook)
        self.battery_tab_frame = ttk.Frame(self.notebook)

        self.notebook.add(self.main_tabs_frame, text="Dashboard Tabs")
        self.notebook.add(self.data_tab_frame, text="Data")
        self.notebook.add(self.connection_tab_frame, text="Connection")
        self.notebook.add(self.network_tab_frame, text="Network")
        self.notebook.add(self.actions_tab_frame, text="Actions")
        self.notebook.add(self.fill_targets_tab_frame, text="Fill Targets")
        self.notebook.add(self.state_tab_frame, text="State Layout")
        self.notebook.add(self.battery_tab_frame, text="Battery")

        self._suspend_events = False
        self._section_title_loaded = ""
        self._build_main_tabs_tab()
        self._build_data_tab()
        self._build_connection_tab()
        self._build_network_tab()
        self._build_actions_tab()
        self._build_fill_targets_tab()
        self._build_state_tab()
        self._build_battery_tab()

        self.load()
        self.after(100, self.focus_force)
        self.notebook.bind("<<NotebookTabChanged>>", self._on_tab_changed)

    def _preset_name_for_path(self, path: Path) -> str:
        resolved = path.resolve()
        for name, preset_path in self.layout_presets.items():
            try:
                if resolved == preset_path.resolve():
                    return name
            except FileNotFoundError:
                if str(resolved) == str(preset_path):
                    return name
        return "custom"

    def _switch_layout_preset(self, preset_name: str) -> None:
        preset_path = self.layout_presets.get(preset_name)
        if preset_path is None:
            return
        self._commit_current_tab()
        self.path = preset_path
        self.status.set(f"Layout path: {self.path}")
        self.load()

    def _browse_layout(self) -> None:
        filename = filedialog.askopenfilename(
            title="Open layout JSON",
            filetypes=[("JSON files", "*.json")],
            initialdir=str(default_layout_path().parent),
        )
        if not filename:
            return
        self._commit_current_tab()
        self.path = Path(filename)
        self.layout_preset_var.set(self._preset_name_for_path(self.path))
        self.load()


if __name__ == "__main__":
    try:
        parser = argparse.ArgumentParser(description="GroundStation layout JSON editor.")
        parser.add_argument(
            "--layout",
            type=Path,
            default=default_layout_path(),
            help="Path to layout JSON file (default: backend/layout/layout.json).",
        )
        args = parser.parse_args()

        app = LayoutEditor(initial_path=args.layout)
        app.mainloop()
    except KeyboardInterrupt:
        print("\nLayout editor interrupted.", file=sys.stderr)
        sys.exit(130)
    except FileNotFoundError as e:
        missing = e.filename or "<unknown>"
        print(f"Error: Required file not found: {missing}", file=sys.stderr)
        print("Hint: verify backend/layout/layout.json exists and paths are correct.", file=sys.stderr)
        sys.exit(1)
    except PermissionError as e:
        print(f"Error: Permission denied: {e}", file=sys.stderr)
        print("Hint: check read/write permissions for the selected layout file.", file=sys.stderr)
        sys.exit(1)
    except Exception as e:
        print(f"Error: layout_gui failed unexpectedly: {e}", file=sys.stderr)
        print("Hint: try validating your JSON layout file and retry.", file=sys.stderr)
        sys.exit(1)
