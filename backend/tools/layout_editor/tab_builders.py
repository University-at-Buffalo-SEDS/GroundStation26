"""Builders for the dashboard, data, connection, network, actions and fill-target tabs."""
import json
import sys
from pathlib import Path

import tkinter as tk
from tkinter import colorchooser, filedialog, messagebox, ttk

from layout_gui_common import *  # noqa: F401,F403


class TabBuildersMixin:
    # ------------------------
    # Dashboard tabs editor
    # ------------------------
    def _build_main_tabs_tab(self) -> None:
        frame = self.main_tabs_frame
        frame.columnconfigure(1, weight=1)
        frame.rowconfigure(0, weight=1)
        self._main_tabs_selected_idx: int | None = None
        self.available_main_tabs = [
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
        ]

        self.main_tabs_list = tk.Listbox(frame, height=16)
        self.main_tabs_list.grid(row=0, column=0, sticky="ns", padx=(0, 10), pady=5)
        self.main_tabs_list.bind("<<ListboxSelect>>", lambda _: self._on_main_tab_select())

        form = ttk.Frame(frame)
        form.grid(row=0, column=1, sticky="nsew")
        form.columnconfigure(1, weight=1)

        ttk.Label(form, text="Available dashboard tab").grid(row=0, column=0, sticky="w")
        self.main_tab_choice = tk.StringVar(value=self.available_main_tabs[0])
        ttk.OptionMenu(form, self.main_tab_choice, self.available_main_tabs[0], *self.available_main_tabs).grid(
            row=0, column=1, sticky="w", padx=6, pady=3
        )

        ttk.Label(
            form,
            text="The runtime dashboard nav follows this list order.",
            foreground="#94a3b8",
        ).grid(row=1, column=0, columnspan=2, sticky="w", pady=(0, 8))

        self.layout_version = self._entry(form, "Layout version", 2)
        self.branding_app_name = self._entry(form, "App name", 3)
        self.branding_dashboard_title = self._entry(form, "Dashboard title", 4)

        ttk.Label(form, text="Tab labels").grid(row=5, column=0, sticky="nw")
        self.tab_label_entries: dict[str, ttk.Entry] = {}
        tab_labels_frame = ttk.Frame(form)
        tab_labels_frame.grid(row=5, column=1, sticky="ew", padx=6, pady=3)
        tab_labels_frame.columnconfigure(1, weight=1)
        for idx, tab_id in enumerate(self.available_main_tabs):
            ttk.Label(tab_labels_frame, text=tab_id).grid(row=idx, column=0, sticky="w")
            entry = ttk.Entry(tab_labels_frame)
            entry.grid(row=idx, column=1, sticky="ew", padx=6, pady=2)
            self.tab_label_entries[tab_id] = entry

        btns = ttk.Frame(form)
        btns.grid(row=6, column=1, sticky="w", pady=8)
        ttk.Button(btns, text="Add", command=self._add_main_tab_item).pack(side=tk.LEFT, padx=4)
        ttk.Button(btns, text="Remove", command=self._remove_main_tab_item).pack(side=tk.LEFT, padx=4)
        ttk.Button(btns, text="Up", command=lambda: self._move_main_tab_item(-1)).pack(side=tk.LEFT, padx=4)
        ttk.Button(btns, text="Down", command=lambda: self._move_main_tab_item(1)).pack(side=tk.LEFT, padx=4)

        self.theme_entries: dict[str, ttk.Entry] = {}
        theme_fields = [
            ("App background", "app_background"),
            ("Panel background", "panel_background"),
            ("Panel alt background", "panel_background_alt"),
            ("Overlay background", "overlay_background"),
            ("Border", "border"),
            ("Strong border", "border_strong"),
            ("Soft border", "border_soft"),
            ("Primary text", "text_primary"),
            ("Secondary text", "text_secondary"),
            ("Muted text", "text_muted"),
            ("Soft text", "text_soft"),
            ("Button background", "button_background"),
            ("Button border", "button_border"),
            ("Button text", "button_text"),
            ("Tab shell background", "tab_shell_background"),
            ("Tab shell border", "tab_shell_border"),
            ("Info accent", "info_accent"),
            ("Info background", "info_background"),
            ("Info text", "info_text"),
            ("Success text", "success_text"),
            ("Warning background", "warning_background"),
            ("Warning border", "warning_border"),
            ("Warning text", "warning_text"),
            ("Error background", "error_background"),
            ("Error border", "error_border"),
            ("Error text", "error_text"),
            ("Notification background", "notification_background"),
            ("Notification border", "notification_border"),
            ("Notification text", "notification_text"),
        ]
        self.theme_frame = ttk.LabelFrame(form, text="Theme")
        self.theme_frame.grid(row=7, column=0, columnspan=2, sticky="nsew", pady=8)
        for col in range(6):
            self.theme_frame.columnconfigure(col, weight=1)
        for idx, (label, key) in enumerate(theme_fields):
            row = idx // 2
            col = (idx % 2) * 2
            entry = self._color_entry_at(self.theme_frame, label, row, col * 2)
            self.theme_entries[key] = entry

        ttk.Label(self.theme_frame, text="Main tab accents").grid(row=15, column=0, sticky="nw")
        self.theme_tab_accent_entries: dict[str, ttk.Entry] = {}
        accents_frame = ttk.Frame(self.theme_frame)
        accents_frame.grid(row=15, column=1, columnspan=3, sticky="ew", padx=6, pady=3)
        accents_frame.columnconfigure(1, weight=1)
        for idx, tab_id in enumerate(self.available_main_tabs):
            ttk.Label(accents_frame, text=tab_id).grid(row=idx, column=0, sticky="w")
            entry = ttk.Entry(accents_frame)
            entry.grid(row=idx, column=1, sticky="ew", padx=6, pady=2)
            ttk.Button(
                accents_frame, text="Pick", command=lambda e=entry: self._pick_color(e)
            ).grid(row=idx, column=2, sticky="w", padx=(0, 6))
            self.theme_tab_accent_entries[tab_id] = entry

    # ------------------------
    # Data tab editor
    # ------------------------
    def _build_data_tab(self) -> None:
        frame = self.data_tab_frame
        frame.columnconfigure(1, weight=1)
        frame.rowconfigure(0, weight=1)
        self._data_selected_idx: int | None = None
        self._data_subtab_selected_idx: int | None = None
        self._data_chart_group_selected_idx: int | None = None
        self._data_summary_item_selected_idx: int | None = None

        self.data_list = tk.Listbox(frame, height=20)
        self.data_list.grid(row=0, column=0, sticky="ns", padx=(0, 10), pady=5)
        self.data_list.bind("<<ListboxSelect>>", lambda _: self._on_data_select())

        form = ttk.Frame(frame)
        form.grid(row=0, column=1, sticky="nsew")
        form.columnconfigure(1, weight=1)

        self.data_id = self._entry(form, "ID", 0)
        self.data_label = self._entry(form, "Label", 1)
        self.data_channels = self._entry(form, "Channels (comma)", 2)
        self.data_sender_split_types = self._entry(form, "Sender-split data types", 3)
        self.data_chart = tk.BooleanVar(value=True)
        ttk.Checkbutton(form, text="Chart enabled", variable=self.data_chart).grid(
            row=4, column=1, sticky="w", pady=(6, 6)
        )
        self.data_is_valve = tk.BooleanVar(value=False)
        ttk.Checkbutton(form, text="Has labels", variable=self.data_is_valve, command=self._sync_data_bool_fields).grid(
            row=5, column=1, sticky="w", pady=(0, 6)
        )
        self.data_bool_true_label = ttk.Label(form, text="True label")
        self.data_bool_true_label.grid(row=6, column=0, sticky="w")
        self.data_bool_true = ttk.Entry(form)
        self.data_bool_true.grid(row=6, column=1, columnspan=2, sticky="ew", padx=6, pady=3)

        self.data_bool_false_label = ttk.Label(form, text="False label")
        self.data_bool_false_label.grid(row=7, column=0, sticky="w")
        self.data_bool_false = ttk.Entry(form)
        self.data_bool_false.grid(row=7, column=1, columnspan=2, sticky="ew", padx=6, pady=3)

        self.data_bool_unknown_label = ttk.Label(form, text="Unknown label")
        self.data_bool_unknown_label.grid(row=8, column=0, sticky="w")
        self.data_bool_unknown = ttk.Entry(form)
        self.data_bool_unknown.grid(row=8, column=1, columnspan=2, sticky="ew", padx=6, pady=3)
        self.data_bool_per_channel_label = ttk.Label(
            form, text="Per-channel labels (true,false,unknown | ...)"
        )
        self.data_bool_per_channel_label.grid(row=9, column=0, sticky="w")
        self.data_bool_per_channel = ttk.Entry(form)
        self.data_bool_per_channel.grid(row=9, column=1, columnspan=2, sticky="ew", padx=6, pady=3)
        self.data_bool_per_channel_hint = ttk.Label(
            form,
            text="Example: Open,Closed,Unknown | Installed,Removed,Unknown",
            foreground="#94a3b8",
        )
        self.data_bool_per_channel_hint.grid(row=10, column=1, columnspan=2, sticky="w", padx=6)

        self.data_channel_formatters_frame = ttk.LabelFrame(form, text="Channel formatters")
        self.data_channel_formatters_frame.grid(row=11, column=0, columnspan=3, sticky="ew", padx=6, pady=6)
        for col in range(4):
            self.data_channel_formatters_frame.columnconfigure(col, weight=1)
        self.data_formatter_channels = tk.Listbox(self.data_channel_formatters_frame, height=5)
        self.data_formatter_channels.grid(row=0, column=0, rowspan=5, sticky="nsew", padx=6, pady=3)
        self.data_formatter_channels.bind("<<ListboxSelect>>", lambda _: self._on_data_formatter_select())
        ttk.Label(self.data_channel_formatters_frame, text="Format kind").grid(row=0, column=1, sticky="w")
        self.data_formatter_kind = tk.StringVar(value="")
        ttk.OptionMenu(
            self.data_channel_formatters_frame,
            self.data_formatter_kind,
            "",
            "",
            "number",
            "integer",
        ).grid(row=0, column=2, sticky="w", padx=6, pady=3)
        self.data_formatter_precision = self._entry(self.data_channel_formatters_frame, "Precision", 1, col=1)
        self.data_formatter_prefix = self._entry(self.data_channel_formatters_frame, "Prefix", 2, col=1)
        self.data_formatter_suffix = self._entry(self.data_channel_formatters_frame, "Suffix", 3, col=1)
        data_formatter_btns = ttk.Frame(self.data_channel_formatters_frame)
        data_formatter_btns.grid(row=4, column=1, columnspan=3, sticky="w", pady=4)
        ttk.Button(data_formatter_btns, text="Apply", command=self._apply_data_formatter).pack(side=tk.LEFT, padx=4)
        ttk.Button(data_formatter_btns, text="Clear", command=self._clear_data_formatter).pack(side=tk.LEFT, padx=4)
        ttk.Button(data_formatter_btns, text="Sync Channels", command=self._sync_data_formatter_channels).pack(
            side=tk.LEFT, padx=4)
        self._data_channel_formatters: list[dict | None] = []
        self._data_formatter_selected_idx: int | None = None

        btns = ttk.Frame(form)
        btns.grid(row=12, column=1, sticky="w", pady=8)
        ttk.Button(btns, text="Add", command=self._add_data_item).pack(side=tk.LEFT, padx=4)
        ttk.Button(btns, text="Remove", command=self._remove_data_item).pack(side=tk.LEFT, padx=4)
        ttk.Button(btns, text="Up", command=lambda: self._move_data_item(-1)).pack(
            side=tk.LEFT, padx=4
        )
        ttk.Button(btns, text="Down", command=lambda: self._move_data_item(1)).pack(
            side=tk.LEFT, padx=4
        )

        self.data_subtabs_frame = ttk.LabelFrame(form, text="Subtabs")
        self.data_subtabs_frame.grid(row=13, column=0, columnspan=3, sticky="ew", padx=6, pady=(8, 4))
        for col in range(4):
            self.data_subtabs_frame.columnconfigure(col, weight=1)
        self.data_subtabs_list = tk.Listbox(self.data_subtabs_frame, height=5)
        self.data_subtabs_list.grid(row=0, column=0, rowspan=7, sticky="nsew", padx=6, pady=3)
        self.data_subtabs_list.bind("<<ListboxSelect>>", lambda _: self._on_data_subtab_select())
        self.data_subtab_id = self._entry(self.data_subtabs_frame, "Subtab ID", 0, col=1)
        self.data_subtab_label = self._entry(self.data_subtabs_frame, "Subtab Label", 1, col=1)
        self.data_subtab_data_type = self._entry(self.data_subtabs_frame, "Data type", 2, col=1)
        self.data_subtab_sender_id = self._entry(self.data_subtabs_frame, "Sender ID", 3, col=1)
        self.data_subtab_channels = self._entry(self.data_subtabs_frame, "Channels (comma)", 4, col=1)
        self.data_subtab_chart = tk.BooleanVar(value=True)
        ttk.Checkbutton(self.data_subtabs_frame, text="Chart enabled", variable=self.data_subtab_chart).grid(
            row=5, column=1, sticky="w", padx=6, pady=3
        )
        self.data_subtab_has_labels = tk.BooleanVar(value=False)
        ttk.Checkbutton(
            self.data_subtabs_frame,
            text="Has labels",
            variable=self.data_subtab_has_labels,
            command=self._sync_data_subtab_bool_fields,
        ).grid(row=5, column=2, sticky="w", padx=6, pady=3)
        self.data_subtab_bool_true_label = ttk.Label(self.data_subtabs_frame, text="True label")
        self.data_subtab_bool_true_label.grid(row=6, column=1, sticky="w")
        self.data_subtab_bool_true = ttk.Entry(self.data_subtabs_frame)
        self.data_subtab_bool_true.grid(row=6, column=2, sticky="ew", padx=6, pady=3)
        self.data_subtab_bool_false_label = ttk.Label(self.data_subtabs_frame, text="False label")
        self.data_subtab_bool_false_label.grid(row=7, column=1, sticky="w")
        self.data_subtab_bool_false = ttk.Entry(self.data_subtabs_frame)
        self.data_subtab_bool_false.grid(row=7, column=2, sticky="ew", padx=6, pady=3)
        self.data_subtab_bool_unknown_label = ttk.Label(self.data_subtabs_frame, text="Unknown label")
        self.data_subtab_bool_unknown_label.grid(row=8, column=1, sticky="w")
        self.data_subtab_bool_unknown = ttk.Entry(self.data_subtabs_frame)
        self.data_subtab_bool_unknown.grid(row=8, column=2, sticky="ew", padx=6, pady=3)
        self.data_subtab_bool_per_channel_label = ttk.Label(
            self.data_subtabs_frame, text="Per-channel labels (true,false,unknown | ...)"
        )
        self.data_subtab_bool_per_channel_label.grid(row=9, column=1, sticky="w")
        self.data_subtab_bool_per_channel = ttk.Entry(self.data_subtabs_frame)
        self.data_subtab_bool_per_channel.grid(row=9, column=2, sticky="ew", padx=6, pady=3)
        self.data_subtab_bool_per_channel_hint = ttk.Label(
            self.data_subtabs_frame,
            text="Example: Open,Closed,Unknown | Installed,Removed,Unknown",
            foreground="#94a3b8",
        )
        self.data_subtab_bool_per_channel_hint.grid(row=10, column=2, sticky="w", padx=6)

        self.data_subtab_channel_formatters_frame = ttk.LabelFrame(self.data_subtabs_frame, text="Channel formatters")
        self.data_subtab_channel_formatters_frame.grid(row=11, column=1, columnspan=3, sticky="ew", padx=6, pady=6)
        for col in range(4):
            self.data_subtab_channel_formatters_frame.columnconfigure(col, weight=1)
        self.data_subtab_formatter_channels = tk.Listbox(self.data_subtab_channel_formatters_frame, height=4)
        self.data_subtab_formatter_channels.grid(row=0, column=0, rowspan=5, sticky="nsew", padx=6, pady=3)
        self.data_subtab_formatter_channels.bind(
            "<<ListboxSelect>>", lambda _: self._on_data_subtab_formatter_select()
        )
        ttk.Label(self.data_subtab_channel_formatters_frame, text="Format kind").grid(row=0, column=1, sticky="w")
        self.data_subtab_formatter_kind = tk.StringVar(value="")
        ttk.OptionMenu(
            self.data_subtab_channel_formatters_frame,
            self.data_subtab_formatter_kind,
            "",
            "",
            "number",
            "integer",
        ).grid(row=0, column=2, sticky="w", padx=6, pady=3)
        self.data_subtab_formatter_precision = self._entry(
            self.data_subtab_channel_formatters_frame, "Precision", 1, col=1
        )
        self.data_subtab_formatter_prefix = self._entry(
            self.data_subtab_channel_formatters_frame, "Prefix", 2, col=1
        )
        self.data_subtab_formatter_suffix = self._entry(
            self.data_subtab_channel_formatters_frame, "Suffix", 3, col=1
        )
        data_subtab_formatter_btns = ttk.Frame(self.data_subtab_channel_formatters_frame)
        data_subtab_formatter_btns.grid(row=4, column=1, columnspan=3, sticky="w", pady=4)
        ttk.Button(
            data_subtab_formatter_btns, text="Apply", command=self._apply_data_subtab_formatter
        ).pack(side=tk.LEFT, padx=4)
        ttk.Button(
            data_subtab_formatter_btns, text="Clear", command=self._clear_data_subtab_formatter
        ).pack(side=tk.LEFT, padx=4)
        ttk.Button(
            data_subtab_formatter_btns, text="Sync Channels", command=self._sync_data_subtab_formatter_channels
        ).pack(side=tk.LEFT, padx=4)
        self._data_subtab_channel_formatters: list[dict | None] = []
        self._data_subtab_formatter_selected_idx: int | None = None
        subtab_btns = ttk.Frame(self.data_subtabs_frame)
        subtab_btns.grid(row=12, column=1, columnspan=3, sticky="w", pady=4)
        ttk.Button(subtab_btns, text="Add", command=self._add_data_subtab).pack(side=tk.LEFT, padx=4)
        ttk.Button(subtab_btns, text="Update", command=self._update_data_subtab).pack(side=tk.LEFT, padx=4)
        ttk.Button(subtab_btns, text="Remove", command=self._remove_data_subtab).pack(side=tk.LEFT, padx=4)
        ttk.Button(subtab_btns, text="Up", command=lambda: self._move_data_subtab(-1)).pack(side=tk.LEFT, padx=4)
        ttk.Button(subtab_btns, text="Down", command=lambda: self._move_data_subtab(1)).pack(side=tk.LEFT, padx=4)
        ttk.Button(subtab_btns, text="Clear Editor", command=self._clear_data_subtab_editor).pack(side=tk.LEFT, padx=4)

        self.data_chart_groups_frame = ttk.LabelFrame(form, text="Chart groups")
        self.data_chart_groups_frame.grid(row=14, column=0, columnspan=3, sticky="ew", padx=6, pady=(8, 4))
        for col in range(4):
            self.data_chart_groups_frame.columnconfigure(col, weight=1)
        self.data_chart_group_scope = tk.StringVar(value="Tab")
        ttk.Label(self.data_chart_groups_frame, textvariable=self.data_chart_group_scope).grid(
            row=0, column=0, columnspan=2, sticky="w", padx=6
        )
        self.data_chart_groups_list = tk.Listbox(self.data_chart_groups_frame, height=5)
        self.data_chart_groups_list.grid(row=1, column=0, rowspan=7, sticky="nsew", padx=6, pady=3)
        self.data_chart_groups_list.bind("<<ListboxSelect>>", lambda _: self._on_data_chart_group_select())
        self.data_chart_group_title = self._entry(self.data_chart_groups_frame, "Title", 1, col=1)
        self.data_chart_group_data_type = self._entry(self.data_chart_groups_frame, "Data type", 2, col=1)
        self.data_chart_group_sender_id = self._entry(self.data_chart_groups_frame, "Sender ID", 3, col=1)
        self.data_chart_group_labels = self._entry(self.data_chart_groups_frame, "Labels (comma)", 4, col=1)
        self.data_chart_group_channels = self._entry(self.data_chart_groups_frame, "Channels (comma)", 5, col=1)
        ttk.Label(self.data_chart_groups_frame, text="Scale mode").grid(row=6, column=1, sticky="w")
        self.data_chart_group_scale_mode = tk.StringVar(value="")
        ttk.OptionMenu(
            self.data_chart_groups_frame,
            self.data_chart_group_scale_mode,
            "",
            "",
            "shared",
            "per_series",
        ).grid(row=6, column=2, sticky="w", padx=6, pady=3)
        chart_group_btns = ttk.Frame(self.data_chart_groups_frame)
        chart_group_btns.grid(row=7, column=1, columnspan=3, sticky="w", pady=4)
        ttk.Button(chart_group_btns, text="Add", command=self._add_data_chart_group).pack(side=tk.LEFT, padx=4)
        ttk.Button(chart_group_btns, text="Update", command=self._update_data_chart_group).pack(side=tk.LEFT, padx=4)
        ttk.Button(chart_group_btns, text="Remove", command=self._remove_data_chart_group).pack(side=tk.LEFT, padx=4)
        ttk.Button(chart_group_btns, text="Up", command=lambda: self._move_data_chart_group(-1)).pack(side=tk.LEFT,
                                                                                                      padx=4)
        ttk.Button(chart_group_btns, text="Down", command=lambda: self._move_data_chart_group(1)).pack(side=tk.LEFT,
                                                                                                       padx=4)
        ttk.Button(chart_group_btns, text="Clear Editor", command=self._clear_data_chart_group_editor).pack(
            side=tk.LEFT, padx=4)

        self.data_summary_items_frame = ttk.LabelFrame(form, text="Summary items")
        self.data_summary_items_frame.grid(row=15, column=0, columnspan=3, sticky="ew", padx=6, pady=(8, 4))
        for col in range(4):
            self.data_summary_items_frame.columnconfigure(col, weight=1)
        self.data_summary_item_scope = tk.StringVar(value="Select a subtab to edit summary items")
        ttk.Label(self.data_summary_items_frame, textvariable=self.data_summary_item_scope).grid(
            row=0, column=0, columnspan=2, sticky="w", padx=6
        )
        self.data_summary_items_list = tk.Listbox(self.data_summary_items_frame, height=5)
        self.data_summary_items_list.grid(row=1, column=0, rowspan=8, sticky="nsew", padx=6, pady=3)
        self.data_summary_items_list.bind("<<ListboxSelect>>", lambda _: self._on_data_summary_item_select())
        self.data_summary_item_label = self._entry(self.data_summary_items_frame, "Label", 1, col=1)
        self.data_summary_item_data_type = self._entry(self.data_summary_items_frame, "Data type", 2, col=1)
        self.data_summary_item_index = self._entry(self.data_summary_items_frame, "Index", 3, col=1)
        self.data_summary_item_sender_id = self._entry(self.data_summary_items_frame, "Sender ID", 4, col=1)
        self.data_summary_item_true = self._entry(self.data_summary_items_frame, "True label", 5, col=1)
        self.data_summary_item_false = self._entry(self.data_summary_items_frame, "False label", 6, col=1)
        self.data_summary_item_unknown = self._entry(self.data_summary_items_frame, "Unknown label", 7, col=1)
        ttk.Label(self.data_summary_items_frame, text="Format kind").grid(row=1, column=2, sticky="w")
        self.data_summary_item_format_kind = tk.StringVar(value="")
        ttk.OptionMenu(
            self.data_summary_items_frame,
            self.data_summary_item_format_kind,
            "",
            "",
            "number",
            "integer",
        ).grid(row=1, column=3, sticky="w", padx=6, pady=3)
        self.data_summary_item_precision = self._entry(self.data_summary_items_frame, "Precision", 2, col=2)
        self.data_summary_item_prefix = self._entry(self.data_summary_items_frame, "Prefix", 3, col=2)
        self.data_summary_item_suffix = self._entry(self.data_summary_items_frame, "Suffix", 4, col=2)
        data_summary_btns = ttk.Frame(self.data_summary_items_frame)
        data_summary_btns.grid(row=8, column=1, columnspan=3, sticky="w", pady=4)
        ttk.Button(data_summary_btns, text="Add", command=self._add_data_summary_item).pack(side=tk.LEFT, padx=4)
        ttk.Button(data_summary_btns, text="Update", command=self._update_data_summary_item).pack(side=tk.LEFT, padx=4)
        ttk.Button(data_summary_btns, text="Remove", command=self._remove_data_summary_item).pack(side=tk.LEFT, padx=4)
        ttk.Button(data_summary_btns, text="Up", command=lambda: self._move_data_summary_item(-1)).pack(side=tk.LEFT,
                                                                                                        padx=4)
        ttk.Button(data_summary_btns, text="Down", command=lambda: self._move_data_summary_item(1)).pack(side=tk.LEFT,
                                                                                                         padx=4)
        ttk.Button(data_summary_btns, text="Clear Editor", command=self._clear_data_summary_item_editor).pack(
            side=tk.LEFT, padx=4)
        self._sync_data_bool_fields()
        self._sync_data_subtab_bool_fields()
        self._sync_data_subtab_formatter_channels()

    # ------------------------
    # Connection tab editor
    # ------------------------
    def _build_connection_tab(self) -> None:
        frame = self.connection_tab_frame
        frame.columnconfigure(1, weight=1)
        frame.rowconfigure(0, weight=1)
        self._conn_selected_idx: int | None = None

        self.conn_list = tk.Listbox(frame, height=20)
        self.conn_list.grid(row=0, column=0, sticky="ns", padx=(0, 10), pady=5)
        self.conn_list.bind("<<ListboxSelect>>", lambda _: self._on_conn_select())

        form = ttk.Frame(frame)
        form.grid(row=0, column=1, sticky="nsew")
        form.columnconfigure(1, weight=1)

        self.conn_kind = tk.StringVar(value="board_status")
        ttk.Label(form, text="Kind").grid(row=0, column=0, sticky="w")
        ttk.OptionMenu(
            form, self.conn_kind, "board_status", "board_status", "latency"
        ).grid(row=0, column=1, sticky="w")
        self.conn_title = self._entry(form, "Title", 1)

        btns = ttk.Frame(form)
        btns.grid(row=2, column=1, sticky="w", pady=8)
        ttk.Button(btns, text="Add", command=self._add_conn_item).pack(side=tk.LEFT, padx=4)
        ttk.Button(btns, text="Remove", command=self._remove_conn_item).pack(
            side=tk.LEFT, padx=4
        )
        ttk.Button(btns, text="Up", command=lambda: self._move_conn_item(-1)).pack(
            side=tk.LEFT, padx=4
        )
        ttk.Button(btns, text="Down", command=lambda: self._move_conn_item(1)).pack(
            side=tk.LEFT, padx=4
        )

    # ------------------------
    # Network tab editor
    # ------------------------
    def _build_network_tab(self) -> None:
        frame = self.network_tab_frame
        frame.columnconfigure(1, weight=1)

        self.network_enabled = tk.BooleanVar(value=False)
        ttk.Checkbutton(frame, text="Enable network tab", variable=self.network_enabled).grid(
            row=0, column=0, columnspan=2, sticky="w", padx=6, pady=(8, 6)
        )
        self.network_title = self._entry(frame, "Title", 1)
        ttk.Label(frame, text="Expected boards").grid(row=2, column=0, sticky="nw", padx=6, pady=(8, 4))
        expected_frame = ttk.Frame(frame)
        expected_frame.grid(row=2, column=1, sticky="w", padx=6, pady=(8, 4))
        self.network_expected_board_vars: dict[str, tk.BooleanVar] = {}
        for idx, (label, sender_id) in enumerate(EXPECTED_BOARD_OPTIONS):
            var = tk.BooleanVar(value=False)
            self.network_expected_board_vars[sender_id] = var
            ttk.Checkbutton(expected_frame, text=label, variable=var).grid(
                row=idx // 2, column=idx % 2, sticky="w", padx=(0, 16), pady=2
            )

    # ------------------------
    # Actions tab editor
    # ------------------------
    def _build_actions_tab(self) -> None:
        frame = self.actions_tab_frame
        frame.columnconfigure(1, weight=1)
        frame.rowconfigure(0, weight=1)
        self._actions_selected_idx: int | None = None
        self._state_entry_selected_idx: int | None = None
        self._state_section_selected_idx: int | None = None
        self._state_widget_selected_idx: int | None = None

        self.actions_list = tk.Listbox(frame, height=20)
        self.actions_list.grid(row=0, column=0, sticky="ns", padx=(0, 10), pady=5)
        self.actions_list.bind("<<ListboxSelect>>", lambda _: self._on_action_select())

        form = ttk.Frame(frame)
        form.grid(row=0, column=1, sticky="nsew")
        form.columnconfigure(1, weight=1)

        self.disable_actions_by_default = tk.BooleanVar(value=False)
        ttk.Checkbutton(
            form,
            text="Disable actions by default",
            variable=self.disable_actions_by_default,
            command=self._store_actions_defaults,
        ).grid(row=0, column=1, sticky="w", pady=(0, 8))
        self.show_flight_setup = tk.BooleanVar(value=True)
        ttk.Checkbutton(
            form,
            text="Show flight setup controls",
            variable=self.show_flight_setup,
            command=self._store_actions_defaults,
        ).grid(row=1, column=1, sticky="w", pady=(0, 4))
        self.show_fill_targets = tk.BooleanVar(value=True)
        ttk.Checkbutton(
            form,
            text="Show fill targets controls",
            variable=self.show_fill_targets,
            command=self._store_actions_defaults,
        ).grid(row=2, column=1, sticky="w", pady=(0, 4))
        self.fill_targets_require_actions_enabled = tk.BooleanVar(value=True)
        ttk.Checkbutton(
            form,
            text="Require actions enabled for fill targets",
            variable=self.fill_targets_require_actions_enabled,
            command=self._store_actions_defaults,
        ).grid(row=3, column=1, sticky="w", pady=(0, 8))

        self.action_label = self._entry(form, "Label", 4)
        self.action_cmd = self._entry(form, "Command", 5)
        self.action_border = self._color_entry(form, "Border color", 6)
        self.action_bg = self._color_entry(form, "Background color", 7)
        self.action_fg = self._color_entry(form, "Text color", 8)
        self.action_illuminated = tk.BooleanVar(value=False)
        ttk.Checkbutton(form, text="Illuminated", variable=self.action_illuminated).grid(
            row=9, column=1, sticky="w", pady=(0, 4)
        )
        self.action_spacer_before = tk.BooleanVar(value=False)
        ttk.Checkbutton(form, text="Spacer before", variable=self.action_spacer_before).grid(
            row=10, column=1, sticky="w", pady=(0, 4)
        )
        self.action_spacer_after = tk.BooleanVar(value=False)
        ttk.Checkbutton(form, text="Spacer after", variable=self.action_spacer_after).grid(
            row=10, column=2, sticky="w", pady=(0, 4)
        )
        self.action_new_row_before = tk.BooleanVar(value=False)
        ttk.Checkbutton(form, text="New row before", variable=self.action_new_row_before).grid(
            row=11, column=1, sticky="w", pady=(0, 4)
        )
        self.action_new_row_after = tk.BooleanVar(value=False)
        ttk.Checkbutton(form, text="New row after", variable=self.action_new_row_after).grid(
            row=11, column=2, sticky="w", pady=(0, 4)
        )
        self.action_spacer_row_before = tk.BooleanVar(value=False)
        ttk.Checkbutton(form, text="Spacer row before", variable=self.action_spacer_row_before).grid(
            row=12, column=1, sticky="w", pady=(0, 4)
        )
        self.action_spacer_row_after = tk.BooleanVar(value=False)
        ttk.Checkbutton(form, text="Spacer row after", variable=self.action_spacer_row_after).grid(
            row=12, column=2, sticky="w", pady=(0, 4)
        )

        btns = ttk.Frame(form)
        btns.grid(row=13, column=1, sticky="w", pady=8)
        ttk.Button(btns, text="Add", command=self._add_action_item).pack(side=tk.LEFT, padx=4)
        ttk.Button(btns, text="Remove", command=self._remove_action_item).pack(
            side=tk.LEFT, padx=4
        )
        ttk.Button(btns, text="Up", command=lambda: self._move_action_item(-1)).pack(
            side=tk.LEFT, padx=4
        )
        ttk.Button(btns, text="Down", command=lambda: self._move_action_item(1)).pack(
            side=tk.LEFT, padx=4
        )

    # ------------------------
    # Fill targets editor
    # ------------------------
    def _build_fill_targets_tab(self) -> None:
        frame = self.fill_targets_tab_frame
        frame.columnconfigure(0, weight=1)

        self.fill_targets_status = tk.StringVar(value=f"Fill target path: {self.fill_targets_path}")
        ttk.Label(frame, textvariable=self.fill_targets_status, anchor="w").grid(
            row=0, column=0, sticky="ew", padx=8, pady=(8, 12)
        )

        form = ttk.Frame(frame)
        form.grid(row=1, column=0, sticky="nsew", padx=8)
        for col in range(3):
            form.columnconfigure(col, weight=1)

        ttk.Label(form, text="Fluid").grid(row=0, column=0, sticky="w", padx=6, pady=3)
        ttk.Label(form, text="Target mass (kg)").grid(row=0, column=1, sticky="w", padx=6, pady=3)
        ttk.Label(form, text="Target pressure (psi)").grid(row=0, column=2, sticky="w", padx=6, pady=3)

        ttk.Label(form, text="Nitrogen").grid(row=1, column=0, sticky="w", padx=6, pady=3)
        self.nitrogen_target_mass = ttk.Entry(form)
        self.nitrogen_target_mass.grid(row=1, column=1, sticky="ew", padx=6, pady=3)
        self.nitrogen_target_pressure = ttk.Entry(form)
        self.nitrogen_target_pressure.grid(row=1, column=2, sticky="ew", padx=6, pady=3)

        ttk.Label(form, text="Nitrous").grid(row=2, column=0, sticky="w", padx=6, pady=3)
        self.nitrous_target_mass = ttk.Entry(form)
        self.nitrous_target_mass.grid(row=2, column=1, sticky="ew", padx=6, pady=3)
        self.nitrous_target_pressure = ttk.Entry(form)
        self.nitrous_target_pressure.grid(row=2, column=2, sticky="ew", padx=6, pady=3)

        btns = ttk.Frame(form)
        btns.grid(row=3, column=1, columnspan=2, sticky="w", pady=8)
        ttk.Button(btns, text="Reload Fill Targets", command=self._load_fill_targets_file).pack(
            side=tk.LEFT, padx=4
        )
        ttk.Button(btns, text="Save Fill Targets", command=self._save_fill_targets_file).pack(
            side=tk.LEFT, padx=4
        )
