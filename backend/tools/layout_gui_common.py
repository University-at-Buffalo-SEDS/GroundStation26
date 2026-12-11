"""Layout presets, defaults and validation shared by the layout editor."""
import json
from pathlib import Path


EXPECTED_BOARD_OPTIONS = [
    ("Flight Computer (FC)", "FC"),
    ("RF Board (RF)", "RF"),
    ("Power Board (PB)", "PB"),
    ("Valve Board (VB)", "VB"),
    ("Gateway Board (GB)", "GB"),
    ("Actuator Board (AB)", "AB"),
    ("DAQ Board (DAQ)", "DAQ"),
]


def known_layout_paths() -> dict[str, Path]:
    backend_dir = Path(__file__).resolve().parents[1]
    layout_dir = backend_dir / "layout"
    return {
        "default": layout_dir / "layout.json",
        "hitl": layout_dir / "layout_hitl.json",
        "test_fire": layout_dir / "layout_test_fire.json",
    }


def default_layout_path() -> Path:
    return known_layout_paths()["default"]


def default_fill_targets_path() -> Path:
    backend_dir = Path(__file__).resolve().parents[1]
    return backend_dir / "config" / "fill_targets.json"


def default_fill_targets() -> dict:
    return {
        "version": 1,
        "nitrogen": {
            "target_mass_kg": 10.0,
            "target_pressure_psi": 120.0,
        },
        "nitrous": {
            "target_mass_kg": 10.0,
            "target_pressure_psi": 745.0,
        },
    }


def default_layout() -> dict:
    return {
        "version": 1,
        "branding": {
            "app_name": None,
            "dashboard_title": None,
            "tab_labels": {},
        },
        "theme": {
            "app_background": "#020617",
            "panel_background": "#0b1220",
            "panel_background_alt": "#0f172a",
            "overlay_background": "#020617ee",
            "border": "#334155",
            "border_strong": "#4b5563",
            "border_soft": "#1f2937",
            "text_primary": "#e5e7eb",
            "text_secondary": "#cbd5e1",
            "text_muted": "#94a3b8",
            "text_soft": "#9ca3af",
            "button_background": "#111827",
            "button_border": "#334155",
            "button_text": "#e5e7eb",
            "tab_shell_background": "#020617ee",
            "tab_shell_border": "#4b5563",
            "info_accent": "#60a5fa",
            "info_background": "#0b1a33",
            "info_text": "#bfdbfe",
            "success_text": "#22c55e",
            "warning_background": "#451a03",
            "warning_border": "#f59e0b",
            "warning_text": "#fde68a",
            "error_background": "#450a0a",
            "error_border": "#ef4444",
            "error_text": "#fecaca",
            "notification_background": "#0b1f4d",
            "notification_border": "#2563eb",
            "notification_text": "#bfdbfe",
            "main_tab_accents": {
                "state": "#38bdf8",
                "connection-status": "#06b6d4",
                "detailed": "#0ea5e9",
                "map": "#22c55e",
                "actions": "#a78bfa",
                "firmware-update": "#22d3ee",
                "calibration": "#14b8a6",
                "notifications": "#3b82f6",
                "warnings": "#facc15",
                "errors": "#ef4444",
                "data": "#f97316",
                "network-topology": "#8b5cf6"
            }
        },
        "main_tabs": [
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
        "connection_tab": {"sections": []},
        "network_tab": {
            "enabled": False,
            "title": "SEDSnet Network",
            "expected_boards": ["FC", "RF", "PB", "VB", "GB", "AB", "DAQ"],
        },
        "actions_tab": {
            "disable_actions_by_default": False,
            "show_flight_setup": True,
            "show_fill_targets": True,
            "fill_targets_require_actions_enabled": True,
            "actions": [],
        },
        "data_tab": {"sender_split_data_types": [], "tabs": []},
        "state_tab": {"states": []},
        "battery": {
            "estimator": {"window_seconds": 300, "min_drop_rate_v_per_min": 0.005},
            "sources": [],
        },
    }


def validate_layout(data: dict) -> list[str]:
    errors: list[str] = []
    if not isinstance(data, dict):
        return ["Layout root must be an object."]

    for key in (
            "version",
            "main_tabs",
            "connection_tab",
            "network_tab",
            "actions_tab",
            "data_tab",
            "state_tab",
    ):
        if key not in data:
            errors.append(f"Missing top-level key: {key}")

    main_tabs = data.get("main_tabs", [])
    if not isinstance(main_tabs, list):
        errors.append("main_tabs must be a list.")

    network = data.get("network_tab", {})
    if not isinstance(network, dict):
        errors.append("network_tab must be an object.")
    elif not isinstance(network.get("expected_boards", []), list):
        errors.append("network_tab.expected_boards must be a list.")

    connection = data.get("connection_tab", {})
    if not isinstance(connection, dict) or not isinstance(connection.get("sections", []), list):
        errors.append("connection_tab.sections must be a list.")

    actions = data.get("actions_tab", {})
    if not isinstance(actions, dict) or not isinstance(actions.get("actions", []), list):
        errors.append("actions_tab.actions must be a list.")

    data_tab = data.get("data_tab", {})
    if not isinstance(data_tab, dict) or not isinstance(data_tab.get("tabs", []), list):
        errors.append("data_tab.tabs must be a list.")
    elif not isinstance(data_tab.get("sender_split_data_types", []), list):
        errors.append("data_tab.sender_split_data_types must be a list.")

    state_tab = data.get("state_tab", {})
    if not isinstance(state_tab, dict) or not isinstance(state_tab.get("states", []), list):
        errors.append("state_tab.states must be a list.")

    battery = data.get("battery", {})
    if battery and (not isinstance(battery, dict) or not isinstance(battery.get("sources", []), list)):
        errors.append("battery.sources must be a list.")

    return errors
