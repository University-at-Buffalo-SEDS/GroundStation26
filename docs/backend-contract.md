# Backend contract

## Stored KG1000 source profiles

`GET /api/calibration` includes `kg1000_profile_status`. The legacy
calibration slot is `ch1` and its conventional input is `amp1`. This
revision reports `selector_supported: false` and `confirmed_input: null`.
The independent `has_local_archive` boolean says whether the calibration
file contains a non-null archive. It makes no claim about calibration
validity or the physical source connected to the board.
[Calibration response example](frontend/api.md#read-only-calibration-source-information)

For local file compatibility, an optional `kg1000_input_profiles` member
preserves source-keyed JSON during startup migration, restart and ordinary
channel edits. A file predating the archive retains its established
calibration and produces no inferred differential profile. Archive values,
including operator notes and unknown future metadata, stay in the local
calibration file and its backups. They are excluded from calibration HTTP
responses, WebSocket updates, mission documents and recording metadata.
An unrelated editor write cannot replace the station's saved archive.
