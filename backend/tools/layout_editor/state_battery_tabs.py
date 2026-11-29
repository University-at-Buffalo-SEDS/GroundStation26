"""Builders for the state and battery tabs."""
import json
import sys
from pathlib import Path

import tkinter as tk
from tkinter import colorchooser, filedialog, messagebox, ttk

from layout_gui_common import *  # noqa: F401,F403


class StateBatteryTabsMixin:
    # ------------------------
    # State tab editor
    # ------------------------
    def _build_state_tab(self) -> None:
        frame = self.state_tab_frame
        frame.columnconfigure(2, weight=1)
        frame.rowconfigure(1, weight=1)

        # State entries
        ttk.Label(frame, text="State entries").grid(row=0, column=0, sticky="w")
        self.state_entry_list = tk.Listbox(frame, height=18)
        self.state_entry_list.grid(row=1, column=0, sticky="ns", padx=(0, 10))
        self.state_entry_list.bind("<<ListboxSelect>>", lambda _: self._on_state_entry_select())

        # Sections
        ttk.Label(frame, text="Sections").grid(row=0, column=1, sticky="w")
        self.section_list = tk.Listbox(frame, height=18)
        self.section_list.grid(row=1, column=1, sticky="ns", padx=(0, 10))
        self.section_list.bind("<<ListboxSelect>>", lambda _: self._on_section_select())
        self.section_list.bind("<ButtonRelease-1>", lambda _: self._on_section_select())
        self.section_list.bind("<KeyRelease-Up>", lambda _: self._on_section_select())
        self.section_list.bind("<KeyRelease-Down>", lambda _: self._on_section_select())

        # Widgets
        ttk.Label(frame, text="Widgets").grid(row=0, column=2, sticky="w")
        self.widget_list = tk.Listbox(frame, height=18)
        self.widget_list.grid(row=1, column=2, sticky="nsew")
        self.widget_list.bind("<<ListboxSelect>>", lambda _: self._on_widget_select())
        self.widget_list.bind("<ButtonRelease-1>", lambda _: self._on_widget_select())
        self.widget_list.bind("<KeyRelease-Up>", lambda _: self._on_widget_select())
        self.widget_list.bind("<KeyRelease-Down>", lambda _: self._on_widget_select())

        form = ttk.Frame(frame)
        form.grid(row=2, column=0, columnspan=3, sticky="ew", pady=10)
        for col in range(6):
            form.columnconfigure(col, weight=1)

        # State entry row
        ttk.Label(form, text="States (comma)").grid(row=0, column=0, sticky="w")
        self.state_states = ttk.Entry(form)
        self.state_states.grid(row=0, column=1, columnspan=3, sticky="ew", padx=6, pady=3)
        ttk.Button(form, text="Add State Entry", command=self._add_state_entry).grid(
            row=1, column=1, padx=6, pady=4, sticky="w"
        )
        ttk.Button(form, text="Up", command=lambda: self._move_state_entry(-1)).grid(
            row=1, column=2, padx=6, pady=4, sticky="w"
        )
        ttk.Button(form, text="Remove State Entry", command=self._remove_state_entry).grid(
            row=1, column=3, padx=6, pady=4, sticky="w"
        )
        ttk.Button(form, text="Down", command=lambda: self._move_state_entry(1)).grid(
            row=1, column=4, padx=6, pady=4, sticky="w"
        )

        # Section row
        ttk.Label(form, text="Section title").grid(row=2, column=0, sticky="w")
        self.section_title = ttk.Entry(form)
        self.section_title.grid(row=2, column=1, columnspan=3, sticky="ew", padx=6, pady=3)
        self.section_title.bind("<KeyRelease>", lambda _: self._update_section_title_live())
        ttk.Label(form, text="Value layout").grid(row=2, column=4, sticky="w")
        self.section_value_layout = tk.StringVar(value="auto")
        ttk.OptionMenu(
            form,
            self.section_value_layout,
            "auto",
            "auto",
            "horizontal",
            "vertical",
            command=lambda _: self._update_section_title_live(),
        ).grid(row=2, column=5, sticky="ew", padx=6, pady=3)
        self.section_style_frame = ttk.LabelFrame(form, text="Section style")
        self.section_style_frame.grid(row=3, column=4, rowspan=1, columnspan=2, sticky="nsew", padx=6, pady=3)
        self.section_style_frame.columnconfigure(1, weight=1)
        self.section_bg = self._color_entry(self.section_style_frame, "Background", 0)
        self.section_border = self._color_entry(self.section_style_frame, "Border", 1)
        self.section_title_color = self._color_entry(self.section_style_frame, "Title color", 2)
        ttk.Button(form, text="Add Section", command=self._add_section).grid(
            row=3, column=1, padx=6, pady=4, sticky="w"
        )
        ttk.Button(form, text="Up", command=lambda: self._move_section(-1)).grid(
            row=3, column=2, padx=6, pady=4, sticky="w"
        )
        ttk.Button(form, text="Remove Section", command=self._remove_section).grid(
            row=3, column=3, padx=6, pady=4, sticky="w"
        )
        ttk.Button(form, text="Down", command=lambda: self._move_section(1)).grid(
            row=3, column=4, padx=6, pady=4, sticky="w"
        )

        # Widget row
        ttk.Label(form, text="Widget kind").grid(row=4, column=0, sticky="w")
        self.widget_kind = tk.StringVar(value="summary")
        ttk.OptionMenu(
            form,
            self.widget_kind,
            "summary",
            "board_status",
            "summary",
            "chart",
            "valve_state",
            "map",
            "actions",
        ).grid(row=4, column=1, sticky="w", padx=6, pady=3)

        ttk.Label(form, text="Data type").grid(row=4, column=2, sticky="w")
        self.widget_data_type_label = form.grid_slaves(row=4, column=2)[0]
        self.widget_data_type = ttk.Entry(form)
        self.widget_data_type.grid(row=4, column=3, sticky="ew", padx=6, pady=3)

        ttk.Label(form, text="Chart title").grid(row=5, column=0, sticky="w")
        self.widget_chart_title_label = form.grid_slaves(row=5, column=0)[0]
        self.widget_chart_title = ttk.Entry(form)
        self.widget_chart_title.grid(row=5, column=1, sticky="ew", padx=6, pady=3)

        ttk.Label(form, text="Width").grid(row=5, column=2, sticky="w")
        self.widget_width_label = form.grid_slaves(row=5, column=2)[0]
        self.widget_width = ttk.Entry(form)
        self.widget_width.grid(row=5, column=3, sticky="ew", padx=6, pady=3)

        ttk.Label(form, text="Height").grid(row=6, column=0, sticky="w")
        self.widget_height_label = form.grid_slaves(row=6, column=0)[0]
        self.widget_height = ttk.Entry(form)
        self.widget_height.grid(row=6, column=1, sticky="ew", padx=6, pady=3)
        self.widget_full_width = tk.BooleanVar(value=False)
        ttk.Checkbutton(form, text="Full row", variable=self.widget_full_width).grid(
            row=6, column=2, sticky="w", padx=6, pady=3
        )
        ttk.Label(form, text="Width fraction").grid(row=6, column=3, sticky="w")
        self.widget_width_fraction_label = form.grid_slaves(row=6, column=3)[0]
        self.widget_width_fraction = ttk.Entry(form)
        self.widget_width_fraction.grid(row=6, column=4, sticky="ew", padx=6, pady=3)

        self.chart_series_frame = ttk.LabelFrame(form, text="Chart series")
        self.chart_series_frame.grid(row=7, column=0, columnspan=6, sticky="ew", padx=6, pady=(6, 4))
        for col in range(4):
            self.chart_series_frame.columnconfigure(col, weight=1)
        self.chart_series_list = tk.Listbox(self.chart_series_frame, height=4)
        self.chart_series_list.grid(row=0, column=0, rowspan=5, columnspan=2, sticky="nsew", padx=6, pady=3)
        self.chart_series_list.bind("<<ListboxSelect>>", lambda _: self._on_chart_series_select())
        self.chart_series_data_type = self._entry(self.chart_series_frame, "Data type", 0, col=2)
        self.chart_series_index = self._entry(self.chart_series_frame, "Index", 1, col=2)
        self.chart_series_label = self._entry(self.chart_series_frame, "Legend label", 2, col=2)
        chart_series_btns = ttk.Frame(self.chart_series_frame)
        chart_series_btns.grid(row=5, column=0, columnspan=4, sticky="w", pady=4)
        ttk.Button(chart_series_btns, text="Add", command=self._add_chart_series).pack(side=tk.LEFT, padx=4)
        ttk.Button(chart_series_btns, text="Update", command=self._update_chart_series).pack(side=tk.LEFT, padx=4)
        ttk.Button(chart_series_btns, text="Remove", command=self._remove_chart_series).pack(side=tk.LEFT, padx=4)
        ttk.Button(chart_series_btns, text="Up", command=lambda: self._move_chart_series(-1)).pack(side=tk.LEFT, padx=4)
        ttk.Button(chart_series_btns, text="Down", command=lambda: self._move_chart_series(1)).pack(side=tk.LEFT,
                                                                                                    padx=4)
        ttk.Button(chart_series_btns, text="Clear Editor", command=self._clear_chart_series_editor).pack(side=tk.LEFT,
                                                                                                         padx=4)
        self._chart_series: list[dict] = []
        self._chart_series_selected_idx: int | None = None

        self.summary_style_frame = ttk.LabelFrame(form, text="Summary card style")
        self.summary_style_frame.grid(row=4, column=4, rowspan=4, columnspan=2, sticky="nsew", padx=6, pady=3)
        self.summary_style_frame.columnconfigure(1, weight=1)
        self.summary_bg = self._color_entry(self.summary_style_frame, "Background", 0)
        self.summary_border = self._color_entry(self.summary_style_frame, "Border", 1)
        self.summary_label_color = self._color_entry(self.summary_style_frame, "Label color", 2)
        self.summary_value_color = self._color_entry(self.summary_style_frame, "Value color", 3)

        self.widget_valves_label = ttk.Label(form, text="Valves (label:index,...)")
        self.widget_valves_label.grid(row=8, column=0, sticky="w")
        self.widget_valves = ttk.Entry(form)
        self.widget_valves.grid(row=8, column=1, columnspan=3, sticky="ew", padx=6, pady=3)

        self.widget_valve_true_label = ttk.Label(form, text="Valve true label")
        self.widget_valve_true_label.grid(row=9, column=0, sticky="w")
        self.widget_valve_true = ttk.Entry(form)
        self.widget_valve_true.grid(row=9, column=1, columnspan=3, sticky="ew", padx=6, pady=3)

        self.widget_valve_false_label = ttk.Label(form, text="Valve false label")
        self.widget_valve_false_label.grid(row=10, column=0, sticky="w")
        self.widget_valve_false = ttk.Entry(form)
        self.widget_valve_false.grid(row=10, column=1, columnspan=3, sticky="ew", padx=6, pady=3)

        self.widget_valve_unknown_label_text = ttk.Label(form, text="Valve unknown label")
        self.widget_valve_unknown_label_text.grid(row=11, column=0, sticky="w")
        self.widget_valve_unknown_text = ttk.Entry(form)
        self.widget_valve_unknown_text.grid(row=11, column=1, columnspan=3, sticky="ew", padx=6, pady=3)

        self.widget_valve_open_label = ttk.Label(form, text="Open colors (bg,border,fg)")
        self.widget_valve_open_label.grid(row=12, column=0, sticky="w")
        self.widget_valve_open = ttk.Entry(form)
        self.widget_valve_open.grid(row=12, column=1, columnspan=2, sticky="ew", padx=6, pady=3)
        self.widget_valve_open_btns = ttk.Frame(form)
        self.widget_valve_open_btns.grid(row=12, column=3, sticky="w")
        self._add_valve_color_buttons(self.widget_valve_open_btns, self.widget_valve_open)

        self.widget_valve_closed_label = ttk.Label(form, text="Closed colors (bg,border,fg)")
        self.widget_valve_closed_label.grid(row=13, column=0, sticky="w")
        self.widget_valve_closed = ttk.Entry(form)
        self.widget_valve_closed.grid(row=13, column=1, columnspan=2, sticky="ew", padx=6, pady=3)
        self.widget_valve_closed_btns = ttk.Frame(form)
        self.widget_valve_closed_btns.grid(row=13, column=3, sticky="w")
        self._add_valve_color_buttons(self.widget_valve_closed_btns, self.widget_valve_closed)

        self.widget_valve_unknown_label = ttk.Label(form, text="Unknown colors (bg,border,fg)")
        self.widget_valve_unknown_label.grid(row=14, column=0, sticky="w")
        self.widget_valve_unknown = ttk.Entry(form)
        self.widget_valve_unknown.grid(row=14, column=1, columnspan=2, sticky="ew", padx=6, pady=3)
        self.widget_valve_unknown_btns = ttk.Frame(form)
        self.widget_valve_unknown_btns.grid(row=14, column=3, sticky="w")
        self._add_valve_color_buttons(self.widget_valve_unknown_btns, self.widget_valve_unknown)

        self.widget_valve_labels_label = ttk.Label(
            form, text="Valve labels (true,false,unknown | ...)"
        )
        self.widget_valve_labels_label.grid(row=15, column=0, sticky="w")
        self.widget_valve_labels = ttk.Entry(form)
        self.widget_valve_labels.grid(row=15, column=1, columnspan=3, sticky="ew", padx=6, pady=3)
        self.widget_valve_labels_hint = ttk.Label(
            form,
            text="Example: Open,Closed,Unknown | Installed,Removed,Unknown",
            foreground="#94a3b8",
        )
        self.widget_valve_labels_hint.grid(row=16, column=1, columnspan=3, sticky="w", padx=6)

        self.widget_actions_available_label = ttk.Label(form, text="Available actions")
        self.widget_actions_available_label.grid(row=17, column=0, sticky="w")
        self.widget_actions_available = tk.Listbox(form, height=5, selectmode=tk.MULTIPLE)
        self.widget_actions_available.grid(
            row=18, column=0, columnspan=2, sticky="nsew", padx=6, pady=3
        )

        self.widget_actions_selected_label = ttk.Label(form, text="Selected actions")
        self.widget_actions_selected_label.grid(row=17, column=2, sticky="w")
        self.widget_actions_selected = tk.Listbox(form, height=5)
        self.widget_actions_selected.grid(
            row=18, column=2, columnspan=2, sticky="nsew", padx=6, pady=3
        )
        self.widget_actions_labels = [
            self.widget_actions_available_label,
            self.widget_actions_selected_label,
        ]
        self.widget_actions_lists = [self.widget_actions_available, self.widget_actions_selected]
        self._widget_actions_available_cmds: list[str] = []
        self._widget_actions_selected_cmds: list[str] = []

        self.widget_actions_buttons: list[ttk.Button] = []
        action_btns = ttk.Frame(form)
        action_btns.grid(row=19, column=2, columnspan=2, sticky="w", pady=4)
        self.widget_actions_buttons_row = action_btns
        self.widget_actions_buttons.append(
            ttk.Button(action_btns, text="Add →", command=self._add_widget_actions)
        )
        self.widget_actions_buttons[-1].pack(side=tk.LEFT, padx=4)
        self.widget_actions_buttons.append(
            ttk.Button(action_btns, text="Remove", command=self._remove_widget_actions)
        )
        self.widget_actions_buttons[-1].pack(side=tk.LEFT, padx=4)
        self.widget_actions_buttons.append(
            ttk.Button(action_btns, text="Up", command=lambda: self._move_widget_action(-1))
        )
        self.widget_actions_buttons[-1].pack(side=tk.LEFT, padx=4)
        self.widget_actions_buttons.append(
            ttk.Button(action_btns, text="Down", command=lambda: self._move_widget_action(1))
        )
        self.widget_actions_buttons[-1].pack(side=tk.LEFT, padx=4)

        self.summary_items_frame = ttk.LabelFrame(form, text="Summary items")
        self.summary_items_frame.grid(row=20, column=0, columnspan=6, sticky="ew", padx=6, pady=(8, 4))
        for col in range(4):
            self.summary_items_frame.columnconfigure(col, weight=1)
        self.summary_item_list = tk.Listbox(self.summary_items_frame, height=5)
        self.summary_item_list.grid(row=0, column=0, rowspan=6, columnspan=2, sticky="nsew", padx=6, pady=3)
        self.summary_item_list.bind("<<ListboxSelect>>", lambda _: self._on_summary_item_select())
        self.summary_item_label = self._entry(self.summary_items_frame, "Label", 0, col=2)
        self.summary_item_index = self._entry(self.summary_items_frame, "Index", 1, col=2)
        ttk.Label(self.summary_items_frame, text="Format kind").grid(row=2, column=2, sticky="w")
        self.summary_item_format_kind = tk.StringVar(value="")
        ttk.OptionMenu(
            self.summary_items_frame,
            self.summary_item_format_kind,
            "",
            "",
            "number",
            "integer",
        ).grid(row=2, column=3, sticky="w", padx=6, pady=3)
        self.summary_item_precision = self._entry(self.summary_items_frame, "Precision", 3, col=2)
        self.summary_item_prefix = self._entry(self.summary_items_frame, "Prefix", 4, col=2)
        self.summary_item_suffix = self._entry(self.summary_items_frame, "Suffix", 5, col=2)
        summary_item_btns = ttk.Frame(self.summary_items_frame)
        summary_item_btns.grid(row=6, column=0, columnspan=4, sticky="w", pady=4)
        ttk.Button(summary_item_btns, text="Add", command=self._add_summary_item).pack(side=tk.LEFT, padx=4)
        ttk.Button(summary_item_btns, text="Update", command=self._update_summary_item).pack(side=tk.LEFT, padx=4)
        ttk.Button(summary_item_btns, text="Remove", command=self._remove_summary_item).pack(side=tk.LEFT, padx=4)
        ttk.Button(summary_item_btns, text="Up", command=lambda: self._move_summary_item(-1)).pack(side=tk.LEFT, padx=4)
        ttk.Button(summary_item_btns, text="Down", command=lambda: self._move_summary_item(1)).pack(side=tk.LEFT,
                                                                                                    padx=4)
        ttk.Button(summary_item_btns, text="Clear Editor", command=self._clear_summary_item_editor).pack(side=tk.LEFT,
                                                                                                         padx=4)
        self._summary_items: list[dict] = []
        self._summary_item_selected_idx: int | None = None

        ttk.Button(form, text="Add Widget", command=self._add_widget).grid(
            row=21, column=1, padx=6, pady=4, sticky="w"
        )
        ttk.Button(form, text="Up", command=lambda: self._move_widget(-1)).grid(
            row=21, column=2, padx=6, pady=4, sticky="w"
        )
        ttk.Button(form, text="Remove Widget", command=self._remove_widget).grid(
            row=21, column=3, padx=6, pady=4, sticky="w"
        )
        ttk.Button(form, text="Down", command=lambda: self._move_widget(1)).grid(
            row=21, column=4, padx=6, pady=4, sticky="w"
        )

        self.widget_kind.trace_add("write", lambda *_: self._sync_widget_fields())
        self._sync_widget_fields()
        self._set_actions_widget_visibility(False)
        self._set_valve_widget_visibility(False)
        self._set_summary_widget_visibility(False)

    # ------------------------
    # Battery tab editor
    # ------------------------
    def _build_battery_tab(self) -> None:
        frame = self.battery_tab_frame
        frame.columnconfigure(1, weight=1)
        frame.rowconfigure(0, weight=1)
        self._battery_selected_idx: int | None = None

        self.battery_list = tk.Listbox(frame, height=20)
        self.battery_list.grid(row=0, column=0, sticky="ns", padx=(0, 10), pady=5)
        self.battery_list.bind("<<ListboxSelect>>", lambda _: self._on_battery_select())

        form = ttk.Frame(frame)
        form.grid(row=0, column=1, sticky="nsew")
        form.columnconfigure(1, weight=1)

        self.battery_window_seconds = self._entry(form, "Window seconds", 0)
        self.battery_min_drop = self._entry(form, "Min drop rate (V/min)", 1)
        self.battery_id = self._entry(form, "Source ID", 2)
        self.battery_label = self._entry(form, "Label", 3)
        self.battery_sender_id = self._entry(form, "Sender ID", 4)
        self.battery_input_data_type = self._entry(form, "Input data type", 5)
        self.battery_percent_data_type = self._entry(form, "Percent data type", 6)
        self.battery_drop_rate_data_type = self._entry(form, "Drop-rate data type", 7)
        self.battery_remaining_data_type = self._entry(form, "Remaining-min data type", 8)
        self.battery_empty_voltage = self._entry(form, "Min voltage (empty)", 9)
        self.battery_nominal_voltage = self._entry(form, "Nominal voltage (optional)", 10)
        self.battery_full_voltage = self._entry(form, "Max charged voltage (full)", 11)
        self.battery_curve_exponent = self._entry(form, "Curve exponent", 12)

        btns = ttk.Frame(form)
        btns.grid(row=13, column=1, sticky="w", pady=8)
        ttk.Button(btns, text="Add", command=self._add_battery_item).pack(side=tk.LEFT, padx=4)
        ttk.Button(btns, text="Remove", command=self._remove_battery_item).pack(side=tk.LEFT, padx=4)
        ttk.Button(btns, text="Up", command=lambda: self._move_battery_item(-1)).pack(side=tk.LEFT, padx=4)
        ttk.Button(btns, text="Down", command=lambda: self._move_battery_item(1)).pack(side=tk.LEFT, padx=4)
        ttk.Button(btns, text="Add AV Bay Preset", command=self._add_av_bay_battery_preset).pack(
            side=tk.LEFT, padx=4
        )
        ttk.Button(btns, text="Add Valve Board Preset", command=self._add_valve_board_battery_preset).pack(
            side=tk.LEFT, padx=4
        )
        ttk.Button(
            btns,
            text="Add Fill Box Preset",
            command=self._add_fill_box_battery_preset,
        ).pack(side=tk.LEFT, padx=4)
