# Programme output plan

## The first output

An administrator or stream manager creates a read-only source for the current Programme. The clean page carries the director’s selected picture and audience audio. The director may prepare Preview privately and Take it to Programme. Issuing the source, loading a saved presentation, starting the station, and reconnecting the helper must all leave external publishing idle.

For OBS, add the station URL returned when the source is created as a Browser Source. Treat the full URL as a credential. Use a trusted network and HTTPS for remote access. Route browser-source audio through OBS and check the Programme locally before pressing OBS’s own Start Streaming button. Revoking the source at the station ends future authenticated reads. Already received audio or video can remain buffered at the receiver.

## Proposed helper and provider phases

| Phase | Work | Local acceptance |
| --- | --- | --- |
| 1. Clean source | One station-managed credential, revocation, replay-safe rotation, and access restricted to the on-air Programme. | A local viewer can read the selected source. Restart, rotation, revocation, viewer permissions, private Preview and unselected media each have coverage. |
| 2. Programme selection | Freeze the chosen scene and settings at Take. Keep Preview, saved scenes, unselected cameras, precise location and private data out of audience replies. | Compare a local receiver with the director’s Programme during Take, replay, camera loss and station restart. |
| 3. External output | Have the paired helper encode the Programme. Store provider credentials in the helper’s OS credential store. Send the station the destination label and state. Starting requires a fresh explicit manager action. Stop and helper restart leave the output idle. | Use generated media and loopback RTMP/SRT receivers only. Cover an interrupted receiver, invalid credentials, stop, helper restart and a two-hour run. |
| 4. Provider onboarding | Add a manual RTMPS destination first. Consider optional provider sign-in after the team chooses how to manage accounts. | Check the provider adapter against a local test service. Keep production accounts and stream keys outside fixtures. |

The existing helper describes H.264/AAC and up to 720p30. As an initial test budget, a 4 Mbit/s video feed and 128 kbit/s audio require about 3.72 GB for two hours before transport overhead. Measure dropped frames, encoded throughput and end-to-end delay on the selected helper. The station serves the Programme and reports status. Encoding runs on the helper.

The workspace and helper point to the repository’s GPL v2 license file. The station records the bundled HLS.js license in its broadcast guide. Record the exact FFmpeg executable and its build and license information on the helper used for qualification before deciding whether to redistribute it. See the [helper README](../../video_transcoder/README.md), [repository license](../../LICENSE) and [broadcast guide](../backend/broadcast-studio.md).

## App handoff

Stream Manager needs a separate clean-source management action, visible to stream managers and admins, with status, one-time copy, rotation and revocation. Preview selects the proposed scene, camera or recording. Take publishes that choice. The Programme monitor and clean receiver should consume the same audience payload. A provider destination has separate start, stop and on-air status. Opening the page, selecting a destination, switching scenes or copying a key must never request a provider start.

The approved design has a whole 16:9 picture, the data band and the vertical stand. The team still needs to choose the public delay, whether precise GPS may ever appear on a chosen map, and whether provider accounts will use a manually configured stream key or sign-in. Until those settings are decided, proposed external outputs stay off and location stays private.
