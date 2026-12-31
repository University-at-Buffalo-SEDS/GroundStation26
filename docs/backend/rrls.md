# Rocket Recovery and Localization System (RRLS)

RRLS runs the GroundStation backend on a Raspberry Pi 5 with an RFD900x radio.
It needs no attached display or desktop session. The existing WebUI and mobile
API remain available over native HTTP (3000) and HTTPS (443), or Docker ports
80 and 443, through a Wi-Fi router connected to the Pi's
Ethernet port. This Wi-Fi network is separate from the main GroundStation's
network; it is **not** the relay backhaul. Both relay directions use the RFD mesh.

## Radio firmware and addressing

Use RFDesign's **asynchronous mesh** firmware on all three modems, not the
peer-to-peer firmware. Follow the [RFDesign asynchronous manual, sections 3–4](https://rfdesign.com.au/wp-content/uploads/2024/04/RFD900x-Asynchronous-User-Manual-V1.1.pdf).
The register map differs from peer-to-peer firmware:

| Register | Asynchronous meaning | Deployment |
| --- | --- | --- |
| S1 | Serial speed | 115 (115200 baud), matching the host UART |
| S2 | Air speed | 64 (64 kbps); keep below serial speed |
| S7 / S8 | TX / RX encapsulation | 0 / 0; the application provides framing |
| S9 | NETID | Same network ID on all three radios |
| S10 | NODEID | Unique, for example main=1, RRLS=2, rocket=3 |
| S11 | DESTID | Broadcast: 32768 for firmware V2.45F and later; 65535 on earlier versions |
| S12 | TXPOWER | Match the existing approved installation |
| S18 | RTSCTS | Match wiring; current host UART driver uses no RTS/CTS |

`S4` is **MAX_RETRIES**, not transmit power, on asynchronous firmware. Existing
peer-to-peer AT scripts must not be reused. Do not install the manual's fixed
`AT+F` forwarding rules for this application relay: they forward regardless of
the main station's direct-link health. RSSI is not used by this implementation.

## Operation

**Radio slot.** With the slot rules on (the default; `GS_RADIO_SLOTS=0` turns
them off) and the turn grid locked ([radio slot grid](radio-slot-grid.md)) a
standby RRLS owns the last slot of every 200 ms turn (from 164 ms, air ended by
205 ms): its HEALTH, mesh control and its own frames go only there (relayed
data keeps its pacing). It joins by locking the grid (network time and one RF
beacon) and leaves by going silent; nothing is announced. The primary keeps
the slot clear from the first RRLS frame it hears until 10 s after the last
(with no RRLS heard it uses that time itself, except in every fifth turn).
While it hears the primary's operator Abort it repeats that ABORT in its slot
every turn (in the same turn when it heard that turn's copy), stopping within
1 s of the primary stopping (the rocket confirmed Aborted, or Reset). Its own
operator's Abort also waits for its slot there. During a takeover, and while
the primary relies on its relay, it keeps the heard-gap rules.

Raw UART radio links default to `primary`, including a backend launched directly
by systemd. `run_rrls.py` selects `GS_RRLS_ROLE=rrls` for the receiver/relay.
An explicit `GS_RRLS_ROLE=primary` is also accepted. Set `GS_RRLS_ROLE=off` only
when intentionally disabling recovery mesh participation. Other interfaces keep
recovery disabled unless a role is explicitly requested; requesting recovery on
an incompatible interface fails startup. A primary without an available relay
continues attempting the direct avionics path.

The main station emits a small link-health message twice per second. After
three seconds without direct AV-bay packets or radio-window advertisements, it
requests the recovery path. Main-station uplinks keep attempting the direct
path until RRLS confirms readiness for the current session. That readiness
expires after two seconds: an unplugged relay cannot retain the command path.
RRLS sends readiness only during requested recovery, keeping standby silent.
RRLS forwards while that request's two-second lease
is fresh. Five seconds of continuous direct reception (no gap of 1.5 s or more)
restores the direct path, and only after the relay request has stood for at
least 10 s. After a restore, a new relay request needs both the three-second
loss and 10 s on the direct path. A marginal link therefore changes at most once
per 10 s instead of flapping; one-Hz direct reports still count as continuous,
sparse discovery bursts every 2–3 s do not.
A relayed reception never counts as proof that the direct path has recovered.

RRLS offers readiness, and relays the primary's uplink, only while it has heard
a CRC-valid AV-bay frame itself in the last 5 s. With all three radios in one
room and a silent AV bay, a relay cannot help and would only repeat every
primary uplink on the same air (more collisions and CRC rejections); those
frames are counted in `relay_decision.rrls_suppressed_no_av_bay` instead.
`GET /api/rrls/status` reports `relay_decision`: the current request, the
reason and age of its last change (also logged and shown on the topology
page's RRLS node), the transition count, and the direct-frame age and
continuous span.
If the main station disappears altogether, RRLS stops forwarding when the lease
expires but continues receiving and serving its own local recovery data.

In standby RRLS receives and records locally without transmitting its router's
ACKs, discovery, time-source announcements, or local flight commands. While
relaying, it forwards the main station's original command and scheduler bytes,
and returns AV-bay telemetry, opaque transport fragments, and acknowledgements.
Ground-to-rocket traffic uses a separate envelope even on the direct path, so
broadcast ground traffic cannot overwrite rocket-side compact-header templates.
The original SEDSnet bytes, identities and timestamps are preserved; schemas are
still learned dynamically. Recovery wrappers are single-hop and never repeated
by another recovery-wrapper handler.

GPS_DATA has priority 255 on RF and GroundStation. The relay queue sends GPS
first and coalesces pending canonical GPS values to the latest fix. Compact
transport frames retain their order because timestamp deltas may depend on prior
frames. A bounded 256-entry header classification cache recognizes compact GPS
without expanding its payload. It is limited to 64
frames / 64 KiB, drops lower-priority work first, and expires stale pending work.
Forwarding uses the shared UART capacity controller, including per-frame air
cost, outstanding byte debt and the serial quiet interval. With the matched
32 kbit/s application profile, RRLS starts at 35% and can negotiate 50% while
the primary holds 15%; RF uses 35%. Returning to primary 25% requires a
confirmed relay downshift. See [application airtime allocation](radio-budget-operation.md)
for deployment compatibility, conservative startup and configuration faults.

Sparse downlink telemetry and GPS normally expire after 1.5 seconds; other
ordinary work and interactive control retain the default 250 ms deadline. Independent address discovery uses 3 seconds,
operating-mode replies use 5 seconds, and context-bound budget negotiation uses
8 seconds. Started settings transfers retain their existing ownership policy.
Equal-priority work keeps FIFO order. Queue drops are observable rather than an
allocation failure.

RRLS local clients can view recovery telemetry, maps, and recordings and control
local recording. Flight/GSE commands are issued at the main station and relayed;
RRLS's local flight controls are read-only. GPIO panel setup and the autonomous
fill-safety task are disabled in this role. No fill-system UART is opened.

The WebUI displays the active direct/recovery path. `GET /api/rrls/status` also
reports role, forwarding, direct age, queue depth, and drop/forward counters.

## Build and run

On the Pi, build the WebUI and backend without local launch GPIO:

```sh
python3 build.py rrls --frontend-dev
```

RRLS uses `backend/comms/rrls.json` by default, separate from the primary station's
`backend/comms/comms.json`. It does not migrate primary/legacy configuration.
Choose the radio once with `python3 run_rrls.py --frontend-dev --radio-port /dev/cu.YOUR_RADIO`
on macOS, or `/dev/serial0` on the Pi. This selection is saved in the RRLS file.
Use `--comms-config FILE` or `GS_RRLS_COMMS_LINK_CONFIG` for a different RRLS file.
An explicit `GS_COMMS_LINK_CONFIG` remains supported; the RRLS-specific setting
has priority. An unplugged radio keeps the WebUI running and retries once per
second; no telemetry is fabricated while disconnected.

The saved communications file has this format:

```json
{
  "version": 1,
  "av_bay": {"interface": "serial", "port": "/dev/serial0", "baud_rate": 115200, "protocol": "raw_uart"}
}
```

RRLS accepts and saves this radio-only file; it creates no fill-system router
side or worker. The primary GroundStation still requires its own fill-system
configuration. Select the RRLS file with `GS_RRLS_COMMS_LINK_CONFIG`.

```sh
GS_COMMS_LINK_CONFIG=/etc/rrls/comms.json python3 run_rrls.py --backend-only-build
```

On macOS, run the same launcher with an unprivileged HTTPS port:

```sh
GS_HTTPS_BIND_ADDRESS=0.0.0.0:3443 python3 run_rrls.py --frontend-dev --radio-port /dev/cu.YOUR_RADIO
```

Open `https://localhost:3443`. Use the Mac's actual `/dev/cu.*` radio device in
`rrls-comms.json`. `run_rrls.py` accepts the same options as
`run_groundstation.py`, including `--debug`, `--backend-only-build`, and `--frontend-dev` (or `frontend_dev`);
it always enables RRLS mode. As with `build.py`, the frontend defaults to `main`;
`--frontend-dev` selects the matching development WebUI. Run `python3 run_rrls.py --help` to list options.

For boot-time operation, adapt [rrls.service](rrls.service) to the installed user
and paths. To switch the RRLS build or run it against a simulated paired primary
from the UI, see [Station mode switch](station-modes.md). `GS_USERS_FILE` selects RRLS's own users file; provision accounts using
the existing GroundStation authentication process. Serve the existing frontend
bundle at `frontend/dist/public` under the service working directory. Connect the
phone/tablet to RRLS's router and use `https://<pi-address>` for a native
service, or `https://<pi-address>` with Docker. Both roles automatically generate
persistent self-signed certificates; see [HTTPS setup](https.md).

For Docker RRLS, use:

```sh
GS_TLS_NAMES=rrls.local,192.168.4.7 docker compose -f docker-compose.yml -f docker-compose.rrls.yml up -d --build
```

Replace the address with RRLS's actual LAN address. Configure/pass through its
radio serial device and communications file as described above. The HTTPS
configuration is shared with the main GroundStation; RRLS uses its own stored identity.

Deploy the matching RF-board firmware too: it ignores host-only recovery envelopes, validates/unwraps avionics uplinks
before generic network parsing, and gives GPS first priority.
The modem firmware and STM32 RF-board firmware are separate updates.

## Validation scope

Regression tests cover standby silence, lease expiry, corrupt/reordered health,
primary restarts, loop suppression, stable direct-path restoration, opaque
fragment preservation, FIFO controls, queue pressure, and GPS coalescing. A
600-second logical mesh test includes repeated direct-link outages and commands.
This is software validation; physical RFD range/collision behavior still needs a
three-radio field test. The earlier seven-board network qualification is
separate from this new recovery-mesh mode.

`--backend-only` / `--backend-only-build` reuses existing WebUI assets unless
`--frontend-dev` explicitly requests rebuilding them. For example,
`python3 run_rrls.py --backend-only --frontend-dev` builds the matching dev WebUI
before starting RRLS. Both builds use the same isolated frontend revision.

## Native app handover and application identity

Pairing is opt-in. It gives both stations one persistent application signing
identity, independent of HTTP, HTTPS certificates, or a reverse proxy.

**From the UI (no file copying).** Both stations need their radio roles and the
RRLS must hear the primary. The primary shows a one-time code; the RRLS's
administrator enters it. Nothing else needs comparing or confirming.

1. On the **primary**, an application administrator opens **Settings > Ground
   Station > Station pairing** and selects **Show a pairing code**. The page shows
   an 8-character code such as `7K3M-9QXA`, how long it stays valid (five
   minutes) and how many tries are left (three).
2. Read the code to the RRLS operator (voice, radio, in person). Do not send a
   screenshot to a shared channel: anyone who has the code within its five
   minutes can try to use it.
3. On the **RRLS**, an application administrator opens the same page, types the
   code into **Code from the primary** (upper or lower case, with or without the
   hyphen; `O`/`I`/`L` are read as `0`/`1`) and selects **Pair**.
4. Within a few seconds both pages show **Paired**. Restart both services so
   signed control, settings and checklist sync, mode sync and handover start
   with the new identity.

If the RRLS reports that the primary's answer did not match, the code was
mistyped, expired or used up, or another station answered: check the code on
the primary and enter it again. Each RRLS try uses one of the code's three
tries; after three failed tries, or after five minutes, the code is void and
the primary's administrator shows a new one. A code works for one pairing
only. **Cancel** on either station stops the attempt; nothing is saved. The
page shows paired or not paired, the peer and its address, a short identity
fingerprint (the same on both stations), whether a restart is still needed
and, on RRLS, whether the primary accepts signed requests. **Unpair** deletes
that station's identity; unpair the other station too and restart both. A
station that is already paired (from the UI or `GS_STATION_PAIRING_FILE`)
refuses to start or join a new pairing until it is unpaired, and existing
pairings keep working unchanged: the saved files have the same layout as
before. Only administrators see the code; other accounts see that a window is
open. The code is never written to the log.

How it works (`backend/src/station_pairing/exchange.rs`, protocol `SP\x02` on the
existing settings channel). The code is the password of a standard SPAKE2
password-authenticated key exchange (the RustCrypto `spake2` crate, Ed25519
group; identity A is `gs26-primary`, B is `gs26-rrls`, each bound to the
exchange's random nonce):

| Frame | From | Carries |
|---|---|---|
| HELLO | RRLS | random nonce, the RRLS's SPAKE2 message (33 bytes), its URL |
| KEY | primary | the primary's SPAKE2 message, its URL, the new seed and installation id sealed (ChaCha20-Poly1305) under the session key |
| CONFIRM | RRLS | Ed25519 signature by the new identity over the transcript |
| DONE | primary | the same from the primary |

The session key is HKDF-SHA256 over the SPAKE2 key, with the transcript hash
(nonce, both SPAKE2 messages, both URLs) as salt. Frames stay under 270 bytes.

- Without the code a station derives an unrelated key, and the sealed identity
  does not open. A wrong code, or a message replaced in flight, therefore saves
  nothing on either side; the RRLS reports the failure, which uses up one of
  the code's tries.
- SPAKE2's guarantee: an attacker who does not know the code, even one in the
  middle of the radio link, gets one online guess per exchange it takes part
  in, and the messages it sees allow no offline dictionary attack (they are
  independent of the code without the secret scalars). There is no partition
  leak. The primary answers at most three HELLOs per code, so a relay succeeds
  with probability at most 3 in 2^40 (about one in 370 billion), against one
  in a million for the six-digit comparison this replaces.
- A passive listener learns nothing about the seed. The URLs and both
  messages are bound into the transcript, so neither can be changed in flight.
- Nothing is written until the RRLS has opened the bundle: the primary saves
  only on a CONFIRM signed by the identity it just sealed, the RRLS on the
  primary's signed DONE. A lost DONE is repeated on the RRLS's next CONFIRM
  while the window is open. A HELLO whose message is not a valid SPAKE2
  message gets no answer and does not use up a try.

The result is exactly the `pair_stations.py` layout, written to
`data/station-pairing/` under the service working directory
(`GS_STATION_PAIRING_DIR` overrides), with the seed file mode 0600. The
exchange adds a few hundred bytes of radio traffic only while a window is open.
Frames of the retired compare-the-codes exchange (`SP\x01`) are ignored, so
pair both stations with the same software version.

**From the command line.** Provision both bundles on a trusted machine:

```sh
python3 backend/tools/pair_stations.py --output /private/path/station-pair \
  --primary-url https://groundstation.local --rrls-url https://rrls.local
```

Install `primary/` on the primary station and `rrls/` on RRLS, outside the source
checkout. Set `GS_STATION_PAIRING_FILE` to each station's `pairing.json` (or pass
`--pairing FILE` to `run_groundstation.py` / `run_rrls.py`; see
[rrls.service](rrls.service) for systemd) and restart the service.
`GS_STATION_PAIRING_FILE` takes priority over a pairing saved from the UI, and
the UI cannot unpair it.

Keep `identity.seed` private; it is the installation's application
identity and session-signing key. Do not regenerate it for HTTPS certificate
renewal. The configured URLs may use HTTP or HTTPS and may point at a proxy.
TLS trust is still governed by the app's connection settings. HTTP retains its
normal lack of transport encryption.

A broken or partial pairing never blocks login or primary operation: the
station logs it, shows it on the pairing page and runs unpaired (local
sessions, no shared checklist requirement, its own abort-history identity).
Paired-only features stay off until the pairing is fixed: signed RRLS control,
mode and clock sync, settings and checklist sync, and handover. If one station
saved and the other did not (for example a window expired after one confirm),
unpair the saved one and pair again.

Provision the same username on both servers with the intended local permissions.
Sign in once after enabling pairing to obtain a portable session. The destination
checks both the signed source grant and its current local account: a missing or
disabled account is rejected, and destination permissions cannot exceed either
grant. Remembered logins survive app restarts. Logout clears copies of that
portable session on the device and records a revocation at the current station;
offline servers cannot receive a global logout. Disable the account on both
servers, or rotate the installation key, to revoke access installation-wide.

Native apps keep a healthy connection. On disconnect they sweep UDP 49363 (IPv4
LAN broadcast) and probe configured paired URLs, at most once every five seconds.
Replies must match a fresh nonce, the installation signing key, and a configured
peer identity/role before a session is sent. `/api/station/discovery?nonce=...` is
the corresponding public HTTP discovery endpoint. The native app validates the
portable session at the discovered station, changes address itself, and refreshes
its layout, branding, telemetry and WebSocket. No command is replayed by handover.

A backend behind Docker must publish UDP 49363 as well as its HTTP(S) ports.
`pairing.json`'s `scheme` and `port` describe the client-facing listener/proxy,
not the backend's internal port. `GS_STATION_DISCOVERY_BIND` overrides the UDP
listener (default `0.0.0.0:49363`). The signing identity is application-level; it
is not an HTTPS certificate pin.

Browsers cannot broadcast UDP or share local storage across unrelated origins.
Native apps perform the LAN sweep. An already-open browser page caches the paired
HTTP(S) origins and probes them only after three failed checks of its current
station. It verifies fresh, signed application identities with WebCrypto before
redirecting. Only configured paired origins receive discovery CORS access. This
is best-effort: browser local-network policies, certificate trust and WebCrypto
secure-context requirements still apply. Browsers retain each origin's own saved
login; cross-origin login handoff is not enabled. An unloaded page cannot discover
a replacement server until its application assets can be loaded.

### Observed topology

The network snapshot projects the physical recovery path separately from SDK
logical routes. Recent relayed reception shows GS–RRLS–RF without a direct
GS–RF edge. Direct reception must be observed before the direct edge is shown
again. A delayed READY can establish radio presence without renewing command
readiness. The detail panel distinguishes relayed telemetry from confirmed
command readiness; stale peer observations become offline after 15 seconds.
A previously observed RRLS remains visible in standby. Besides READY and
relayed traffic, a station-mode or command-capability frame from the RRLS that
the primary verified (pairing signature, or the mesh session for an unpaired
mode display) also counts as observation; this adds no radio traffic and grants
no lease. Because standby is otherwise silent, the node is labelled with the age
of that last verified exchange ("RRLS · Standby · seen N s ago") rather than as
live. A never-observed standby radio cannot be inferred from configuration
alone because standby does not advertise SDK discovery. Downstream board connections still come from discovery.

The status API's `forwarded_frames` is a cumulative count of all successful mesh
transmissions, including presence and settings. It does not prove that RRLS is
currently relaying application traffic. Compare `relayed_frames` and
`relay_envelope_bytes` across samples to measure successfully transmitted RRLS
application envelopes. These counters exclude presence/settings messages,
failed writes, cancelled queued work, and the outer UART header. `forwarding`
reports the current relay lease decision; inspect its freshness separately from
cumulative counts.

### Requests through the primary station

With the existing pairing configured on both stations, RRLS automatically negotiates
signed control capabilities from its paired primary. Each station must have exactly
one paired counterparty of the expected role. No additional feature flag is needed.
A connected RRLS sends operator requests through the primary; it does not execute
those hardware commands locally. A normal RRLS build can request commands supported
by a HITL primary without running local HITL behavior.

Both stations check the operator's current enabled account and permissions. The
RRLS checks them when it admits a request and again before each radio copy,
except for a manual Abort: once admitted (named or anonymous), its copies are
never re-checked, so a session that expires or is revoked, an account change
or an unreadable `users.json` cannot drop an admitted stop (Rylan: anonymous
2026-12-30, named 2026-12-31). The primary authorizes every request it
receives, Abort included, against its own accounts. The
primary also checks its current mode and interlocks before admitting a command.
Network UTC changes use the primary's existing time-setting policy. Local bearer
tokens are never sent over the radio. Only one request can be pending; radio retries
retain its exact identity and cannot dispatch the same request twice.

`GET /api/rrls/control` distinguishes a pending request, acceptance by the primary,
rejection and an unknown outcome. Acceptance means the primary admitted the request,
not that a board actuated or acknowledged it. A timeout or disconnect must be resolved
by inspecting actual state before issuing a new request; unknown commands are not
replayed automatically. Temporary capability-discovery loss uses bounded retry
bursts with a cooldown and stops after negotiation succeeds.

The UI polls this local status endpoint without sending radio traffic. Existing
policy controls remain subject to fresh displayed state. The separate **Request
execution at primary** action can actuate if the primary permits it; it uses the
current local account allowlist and signed command catalog while the primary checks
its live policy. It does not claim that an expired displayed interlock is enabled.

Primary valve, fill-board, topology and host-temperature observations can accompany
signed capability and command replies. They retain source ages, add the original
request's whole elapsed time, and expire instead of confirming a requested target.
These are sparse observations, not a continuous telemetry stream. While the
primary's HEALTH is fresh and reports its own direct link (RRLS not relaying)
and no readiness check or command is pending, a paired RRLS sends one signed
observation query every 10 s with a fresh nonce. Query plus reply stay under
55 B/s worst case, about a fifth of the 256 B/s settings allowance. A lost reply
is not retried; rows simply age and expire as before. Host temperature
currently travels from primary to RRLS only.

The same observation carries the primary's HITL valve warning (action policy
`hitl_launch_reset`, see [station-modes.md](station-modes.md)): six more bytes
(its `launch_seen_utc_ms`, 95 of the 96 the observation may use), sent only
while the primary's own policy has the warning, so nothing extra travels
otherwise and no request was added. The RRLS's action policy then has the
primary's warning (time from the primary; the text and valve list are the
shared definitions in `hitl_launch_watch.rs`), so the app's notice and its
post-press alert work on an RRLS too. The RRLS never computes it itself. It is
display only: no enable, admission, takeover or sending changes. A stale
observation keeps the last reported warning (it is a caution about the boards'
state, which only the primary clears after Reset all boards; stale RRLS valve
controls are disabled anyway); with no primary observation (disconnected,
connection changed) and during RRLS takeover (its own policy, in which the
fill-system valves are disabled) there is none.

Update both stations together. An RRLS on older software accepts at most the
89-byte observation and rejects the 95-byte one, so while the primary's HITL
warning is on, that RRLS's view of the primary goes stale: its controls are
disabled and Launch readiness reports "Update both stations". This fails
closed, and ABORT does not depend on the observation; it is the same as the
earlier 87-, 88- and 89-byte extensions. Unknown pressures,
baselines and primary configuration are not replaced by RRLS-local values. A later
host receipt is not proof that a board generated its report after a command.

Besides the command catalog, an RRLS operator can ask the primary to **Clear GSE
abort** (`/api/gse/abort/clear` on RRLS). It travels as the proxy-only catalog
entry `ClearGseAbort` and the primary runs exactly its local endpoint: the
account needs the ValveSelfTest command, the GroundStation must be aborted with
no sequence active and no abort delivery pending, and network time must be
synchronized. It never clears board aborts or the launch lock. An older primary
does not advertise it and the RRLS refuses the request.

**Anonymous Abort.** When a station's `users.json` lets anonymous sessions send
commands (`anonymous.send_commands`) and its `anonymous_command_access` allows
`Abort` (an empty list allows every command), an anonymous or unnamed session's
manual Abort is admitted on the RRLS exactly as on the primary (Rylan,
2026-12-30). It is the same setting and the same rule
(`AuthManager::anonymous_principal`); there is no RRLS-only switch. The RRLS
keeps its own stop at once, raises an operator warning ("RRLS admitted an
Abort from an anonymous session") and forwards the request to the primary
under the reserved actor `(anonymous)` with no credential. The primary
resolves that actor to its own anonymous principal, for Abort only, so it
runs the Abort when its own anonymous access allows Abort and refuses it
otherwise, with a warning that gives the reason ("Primary refused an Abort
the RRLS sent for an anonymous session: ..."; for example its anonymous
access does not allow Abort, or users.json could not be loaded); its
request log names the actor `(anonymous)`. Any other operation under that
actor is refused. Once admitted, an anonymous Abort's radio copies are
never re-checked: a changed setting or an unreadable `users.json` cannot
drop the forward.

A named operator's Abort and an anonymous one are never sent at the same
time. A named Abort pressed while an anonymous one is pending replaces it
as a new request under the named account (the anonymous one is shown
`superseded_by_abort` and held); an anonymous press while a named Abort is
pending is held the same way. The held anonymous Abort resumes as a new
request, sealed with the link's current sequence and time so it gets the
full reply window, when the primary refuses the named request (Denied; the
primary applies its own anonymous rule to the resumed one). A revoked or
expired named session no longer ends the named Abort (its copies are not
re-checked), so the anonymous one stays held behind it. Ending the named
request, taking the held one and resuming it happen under one lock, and an
Abort always wins over any other request found pending. Any other end of
the named request (accepted, stale, unavailable, unknown) discards the held
one. The held press already did its own local stop and radio egress when it
was admitted; only its forward to the primary is held. `GET
/api/rrls/control` shows it in `held` (phase `held_behind_named_abort`).
When it is discarded without the named Abort being accepted (for example
the named Abort's outcome is unknown after a lost reply or a connection
change), `held` turns to phase `discarded` with a text saying the press was
not sent and to check the primary and press ABORT again, and the named
request's own text in `last` says the same. A new request clears that
notice; after an accepted named Abort `held` is simply absent. The primary
may therefore see a second manual ABORT press after a sent named copy;
that is harmless, it only adds an intent epoch.

With anonymous command permission off (`anonymous.send_commands` false) an
anonymous Abort is refused with 401 before any of this, and no warning is
raised. With command permission on but Abort left out of
`anonymous_command_access`, it is refused with 403 and a warning ("RRLS
refused an Abort from an anonymous session: ..."), at most once every 10 s
with the number of refusals since the last one (the log has each refusal).
An unnamed session is refused with 403 under the same rule. Every other
command from an anonymous or unnamed session is still refused on the RRLS.
The warnings are information only.

The name `(anonymous)` is reserved in any letter case: the administration
page refuses it when an account is created or saved, and a `users.json`
entry with that name is skipped at load (an error is logged at most once a
minute, saying whether it was the only administrator; edit `users.json` to
rename it; the rest of the file loads, and the next account save removes
the entry).

Launch, GroundStation Launch and phase steps requested from RRLS are admitted by
the same primary code as a local Launch: a present board reporting Abort blocks
it, the launch lock still needs its release (Reset all boards, or every
present board verified healthy at the primary), and Launch is refused while
supercharge runs. The RRLS additionally needs fresh signed primary board state.

The recovery search (opt-ins, searcher tracks and searched-area clears from
phones connected to the RRLS) is forwarded to the primary over the paired
station link as its lowest traffic (below voice; only air nothing else
wants), and the primary's merged searched area is mirrored back:
see [recovery search, "Through an RRLS"](recovery-search.md#through-an-rrls).
The primary checks each forwarded user against its own accounts; with the
primary unreachable the RRLS keeps its own copy and buffers until the link
returns.

These stay at the primary on purpose: **Reset all boards** and per-board
recovery (their frozen-ticket confirmation is bound to the primary session, and
the launch lock clears only at the primary), GSE sequence start,
pause and cancel, cold-flow override, the dry self-test confirmation,
qualification reset and pressure-limit configuration.

Standalone physical command authority is unavailable: the existing RRLS identity
and board GS-heartbeat ownership do not provide a safe takeover/handover protocol.
Local recording and the separate durable T-clock reset workflow retain their
existing policies. Display-mode synchronization alone does not grant hardware
control authority.
