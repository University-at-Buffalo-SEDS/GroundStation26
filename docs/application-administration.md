# Application administration

The application `admin` role controls accounts and opens the administration
area from the dashboard. Stream-only administrators cannot manage accounts.
Application administrators inherit every application permission, including commands,
calibration, voice and stream management. Hardware interlocks still apply.

Bootstrap an existing account locally, using the same users configuration
file as the backend:

```sh
python3 backend/tools/users_config_gui.py --help
python3 backend/tools/users_config_gui.py set-role USER admin grant
```

Check the tool's `--file` option when the service uses a nondefault path.
This grants the administration role and its full application access.
No account is created or elevated automatically by an upgrade.

The administration page supports account creation, disabling, permissions,
command restrictions, stream roles and password replacement. New passwords
must contain 12–128 characters. Password replacement invalidates existing
sessions; permission revocation also affects existing sessions. The API never
returns password hashes. The station stores only a SHA-256 digest of each
session, watch, stream and upload token; see
[backend/auth-sessions.md](backend/auth-sessions.md). At least one enabled administrator with data access
must remain.

Broadcast, dashboard-view editing and voice controls are linked from the
administration area. Other roles retain their explicit permissions. Creating an account
starts with viewing permission only; grant command access deliberately.
`upload_board_data` ("Upload and stream board data") lets an external board
client such as the HTFP stream live samples and upload its SD files; it grants
no view or command access and anonymous access never holds it. Administrators
also issue board data upload tokens (`gsu1.`) holding only this permission
(docs/integration/external-board-sd-format.md section 5.1), or pair a device
such as the HTFP UI so it receives its own (Settings › Ground Station ›
Pairing › Pair extra hardware; docs/integration/device-pairing.md).
`simulator_settings` ("Edit simulator settings") lets an account change the
live predictor's inputs: the weather sources (on or off), the fill-system
barometer channel and the manual weather entry, and the Simulator's run kind
(automatic, flight or test fire: what the displays put first) (Settings ›
Ground Station › Weather, or the edit sheet on the Simulator page;
docs/live-prediction.md).
It grants **no** command, action, fill or sequence control: every command and
action endpoint still refuses the account. Accounts with command permission
(`send_commands`) hold it implicitly; anonymous access never does (the manual
entry is stamped with the signed-in user). The session reports it as
`can_edit_simulator_settings` (`GET /api/auth/session`).

## Refreshing a signed-in app

When an administrator saves a change to an account’s access in the station,
the affected signed-in apps receive `{"ty":"SessionChanged"}` and can check
their current access with `GET /api/auth/session`. For example, a newly granted
checklist permission appears after that check. The same check runs periodically
in case a notification was missed. A hint carries no identity or permissions.
Changes made outside the running service rely on that periodic check or a
reconnection. See [Signed-in session updates](backend-contract.md#signed-in-session-updates).

## Terminal management over SSH

No graphical desktop or Tk installation is needed:

```sh
python3 backend/tools/users_config_tui.py
# A custom service configuration:
python3 backend/tools/users_config_tui.py --file /path/to/users.json
```

Use `ssh -t` for an interactive terminal. The existing
`python3 backend/tools/users_config_gui.py --tui` entry point also works.
The menu supports accounts, passwords, permissions, role assignment, command
restrictions, calibration access and session lifetime. Password entry is hidden.
Menu **9** edits roles; **7** saves, **8** exits without saving, and **10** reloads.
Changes are local until saved. A stale save is rejected if another administrator
changed the file. Saves replace the file atomically; a new file is owner-only.

The list shows effective permission flags for application admins. Stored flags
remain available when an admin role is revoked. The terminal and CLI tools refuse
to delete, disable or demote the last enabled application admin. Bootstrap a first
admin with `set-role USER admin grant`; granting command access alone does not
make an account an admin. Role and permission changes apply to existing sessions;
reload the dashboard to refresh the controls it displays. Use local `sudo` only
when required by the service users-file ownership.
