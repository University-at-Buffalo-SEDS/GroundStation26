# Pico-Fi Ethernet link

GroundStation uses the Pi’s main Ethernet interface for gateway Pico-Fi TCP traffic and browser/mobile clients. The web UI, camera streams and Pico-Fi share the physical interface and use separate TCP ports. The AV-bay RFD radio retains its 115,200-baud UART connection. I²C is a legacy option and is outside current deployment qualification.

New installations host TCP on the Pi and discover the gateway Pico-Fi automatically. The OS selects an available TCP port; the Pico learns it over the same Ethernet LAN. No fixed Pico or Pi IP is required. Browser/mobile clients continue using the web server's port.

```json
{"interface":"pico_fi_tcp","mode":"server","address":"0.0.0.0:0","discovery":true,"discovery_port":49361}
```

Build the Pico with `pico-fi-gateway-ethernet.json`: automatic MAC from its physical flash identity, DHCP first, then ARP-probed IPv4 link-local addressing if DHCP is unavailable. It discovers GroundStation and connects as a TCP client. UART1 connects to the gateway at 1,000,000 baud. A saved Pico shell override remains authoritative; use `reset` to restore compiled defaults, or explicitly select `set auto` and `set discover`, then `start` (settings persist automatically).

For the reverse direction, build `pico-fi-gateway-ethernet-server.json` and select GroundStation client discovery:

```json
{"interface":"pico_fi_tcp","mode":"client","address":"0.0.0.0:0","discovery":true,"discovery_port":49361}
```

Discovery uses 32-byte versioned UDP messages on port 49361. Disconnected clients query once per second; servers reply at most four times per second. Clients validate the query challenge and peer role, collect offers for 400 ms and choose a stable device identity. A healthy TCP session sends no discovery queries and stays with its current peer. Disconnects restart discovery; old candidates expire. Discovery does not enter SEDSnet, CAN or the RFD link. Allow UDP 49361 and the advertised TCP port on the trusted local Ethernet network. This is compatible-device discovery, not cryptographic authentication.

`discovery_interface` can select the Pi's wired interface (for example `eth0`); otherwise wired interfaces are detected. `allowed_peer` optionally restricts discovery and connections to a specific IP. Existing saved manual configurations retain their addresses; migrating from I²C requires selecting the new `fill_box` configuration explicitly. Manual mode (`discovery:false`) remains available: set matching numeric endpoints, and set `allowed_peer` for a non-loopback GroundStation listener.

### Ubuntu addressing without DHCP

Pico-Fi assigns itself an unused 169.254/16 address after DHCP times out. The Pi's Ethernet manager must also allow IPv4 link-local addressing; the unprivileged backend cannot assign OS addresses. This keeps addressing on the main Ethernet interface. The setup helper only prints configuration and never changes or restarts a live interface:

```sh
python3 backend/tools/ethernet_link_local.py --renderer networkd --interface eth0
python3 backend/tools/ethernet_link_local.py --renderer networkmanager --interface eth0 --connection 'Wired connection 1'
```

For networkd, merge the printed fields into the existing Ethernet definition in `/etc/netplan`, preserving its existing ID, match rules and other settings; back up the file first and use `sudo netplan try` locally. Pass `--netplan-id` when that definition has a different ID. For NetworkManager, use the existing wired connection name and the printed native `ipv4.link-local enabled` setting; Netplan's `link-local` field alone does not enable this alongside DHCP for that renderer. Apply at a suitable maintenance point because changing addressing can interrupt SSH. See the [Netplan addressing documentation](https://netplan.readthedocs.io/en/stable/netplan-yaml/) and [NetworkManager IPv4 configuration](https://networkmanager.pages.freedesktop.org/NetworkManager/NetworkManager/nm-settings-nmcli.html).

Pico-Fi detects address conflicts while probing and after assignment, abandons conflicted addresses, and retries DHCP while disconnected. While link-local is active it also sends a bounded DHCP-presence probe roughly every 15 seconds, with per-device jitter. A fresh matching offer triggers normal DHCP acquisition and reconnects discovery; probes without an offer leave healthy TCP sessions alone. Both TCP roles use the same address-change handling. Both peers must share the same broadcast LAN; discovery is not intended to cross routed networks.

The existing Pico protocol is unchanged: `PICOFI1` handshake, then `B5 4E`, little-endian 16-bit length, and 1–4096 payload bytes. No UART envelope is added inside the TCP frame. Either end can reconnect. Both directions have bounded 128-frame queues and the decoder validates length before allocating a frame. A stalled writer resets the connection after 500 ms; accepted transmit frames from a failed connection are discarded, not replayed into a new session. Network reliability and command expiry remain owned by SEDSnet.

While no Pico-Fi peer is connected (umbilical unplugged), the station's TX worker for that side attempts no writes. Frames the router queued for the side stay queued with their transport owners and move into the worker's backlog as before; on the peer's return the backlog drains with the same priority order as before (an ABORT queued at the return still goes ahead of older housekeeping frames), starting within about a millisecond. The journal gets one line per change, `umbilical_comms peer not connected: writes paused, queued frames held until it returns` and `umbilical_comms peer connected after N s away: writes resumed`, instead of a rate-limited `send_data failed: not connected` line (the worker used to retry the head frame every 10 ms, about 85 failed writes per second). The side handler holds at most 4,096 frame owners (`OWNER_LIMIT`, `telemetry_task/radio_io/transport.rs`); past that it refuses a frame with `side owner tracking busy`, except ABORT, the Abort's `FLIGHT_STATE` = 15 and the safing commands (Pilot close, Vent open, Dump open, Igniter off, Nitrogen close, Nitrous close, the AB overpressure Abort, manual or automatic; `gse::abort_safe_control`), which are never refused by the limit. These are read from a canonical frame only: ABORT by its header alone, `FLIGHT_STATE` and the commands from their decoded payload. Side-transport frames (full, compact or chunked) are never exempt: SEDSnet sends ABORT, `FLIGHT_STATE`, `VALVE_COMMAND` and `ACTUATOR_COMMAND` canonical, and only canonical ABORTs are coalesced while the umbilical is away, so an ABORT arriving any other way stays under the limit. Every other frame, ordinary and launch-class commands included, is limited as before. The exempt frames have no second ceiling and rely on the away handling below: commands queued while the umbilical is away are dropped, and ABORT and `FLIGHT_STATE` = 15 are kept one of each. A newer ABORT queued while the umbilical is away replaces the held one of its kind, operator or automatic, and a newer `FLIGHT_STATE` = 15 replaces the held one, so the station's Abort re-sends and SEDSnet's retries during a long absence do not stack: at most one operator ABORT, one automatic ABORT (`SEDS_AUTO_ABORT_V1:`) and one `FLIGHT_STATE` = 15 wait for the return. A copy replaces only one from the same sender (its wire address), so these limits are per sender: a relayed ABORT, such as the Valve Board's own overpressure ABORT, stays held beside the station's automatic ABORT, and retiring the station's copy cannot leave the relayed one unsent. At most 16 unknown senders (`MAX_HELD_RELAYED_SENDERS`, `away_drops.rs`) are held per kind, so forged radio senders cannot hold one frame each without bound: past that the oldest held frame of an unknown sender of the kind is dropped and its owner released. Known senders are never dropped and do not count: the station's own (GS and RRLS) and the seven boards' (FC, RF, PB, VB, GB, AB, DAQ, and the aliases GW and DAQB), so a board's relayed ABORT, its Abort echo and its `FLIGHT_STATE` = 15 always wait for the return. A cap drop is reported with the other away drops (at most every 10 s while away, and at the return): a journal line `sender cap: more than 16 unknown senders queued Abort frames, dropped the oldest N held (<kind> from sender <wire address> xN, …)` and an operator warning (possible forged traffic, how many were dropped, and whether operator ABORTs were among them). Nothing else changes: no command is sent and no state is set. An automatic ABORT never replaces an operator one: only automatic ABORTs can be retired (`abort_retirement`), and a retired copy is dropped at the return, so the operator ABORT is always written. On the return ABORT goes first and its `FLIGHT_STATE` = 15 right after it. The refusal is logged as `side owner tracking busy`; SEDSnet's own `rx packet busy` and `ordered end-to-end delivery exhausted retries` come from the router's reliable delivery, not from this limit. During a long absence the queue used to fill with the router's own periodic traffic for the side, chiefly its time-sync announcements (once per second while the station leads the clock) and discovery announcements (every 15 s), about 64 frames a minute, reaching the limit about an hour after the start. These housekeeping frames (heartbeats, time sync, discovery announcements) now expire while the peer is away: the worker releases them and their owners as it moves them off the queue, without a log line, and the router sends fresh ones once the peer is back. Only canonical frames expire; a side-transport (SDT) frame is kept, as below. ABORT, `FLIGHT_STATE` and the other network variables are kept (only the newest operator ABORT, the newest automatic ABORT and the newest `FLIGHT_STATE` = 15).

Commands queued for the umbilical while it is unplugged are dropped (`telemetry_task/radio_io/away_drops.rs`). Valve Board and Actuator Board accept a plain `VALVE_COMMAND` newer than their abort/recovery cutoff, so a press from minutes earlier would otherwise act on reconnect. The guarantee: no copy queued while the umbilical was away is written; the router may still retry a command within its retry span (about 5 s, 400 ms x 12), and such a retry is a fresh copy. Each frame is classified once, when the worker moves it off the queue while the peer is away; on the first pass of an absence the commands already moved but not yet written are dropped too. A frame moved after the transport reports the peer back is written as before, so a command queued at the return goes out (one queued in the last millisecond before the worker sees the return counts as fresh).

Dropped:
- `VALVE_COMMAND`, `ACTUATOR_COMMAND` and `FLIGHT_COMMAND`, operator or automatic, except the kept commands below. This includes the launch-class commands `FLIGHT_COMMAND` Launch (1), `VALVE_COMMAND` Sequence (6) and `ACTUATOR_COMMAND` IgniterSequence (14), tagged or not: an unplugged umbilical means the link was severed, and a launch command must not fire late after that (Rylan, msg373). It also includes the station's automatic (0x80-tagged) overpressure commands: Pilot open and close, Vent and Dump open (`VALVE_COMMAND` 0, 1, 2, 3), Nitrogen and Nitrous close and the overpressure abort (`ACTUATOR_COMMAND` 12, 13, 16). Overpressure protection runs on the VB itself (850 psi relief, 950 psi pilot window and Abort) and reaches the AB over the fill CAN bus, so the station's automatic copies are duplicates; see ValveBoard26 Core/Src/overpressure.c;
- `AB_FILL_DRIVE_SETTINGS` drive SET (byte 1 = 1). The tracked drive change re-sends it after a backoff and runs the drive-change gates again before each re-send (`actuator_plumbing/set_resend.rs`);
- `BOARD_RECOVERY_REQUEST` RECOVER, RESYNC and RESET_ANY (byte 1 = 1, 2, 3);
- `DAQ_DAC_COMMAND` (the station's once-a-second lease keepalive and disable) and `DAQ_SD_RETRY`.

Kept, with their dev behaviour and priority order:
- `ABORT` (a late Abort still drives toward the safe state);
- read-only queries: `BOARD_RECOVERY_REQUEST` QUERY and the `AB_FILL_DRIVE_SETTINGS` drive and motion QUERY forms (byte 1 = 0), never counted;
- `FLIGHT_STATE` and the other station network variables, heartbeats, time sync, receipts, discovery and every other frame;
- every side-transport (SDT) frame and every frame failing its CRC: only CRC-valid canonical frames are dropped, since removing a template frame would desynchronize the peer's dictionary.

Copies of the same command sent over the radio are unaffected. Each drop event is one journal line, for example `umbilical_comms peer away: dropped 6 queued commands (FLIGHT_COMMAND x1 operator, VALVE_COMMAND x2 operator, ACTUATOR_COMMAND x1 automatic, BOARD_RECOVERY_REQUEST x1, DAQ_DAC_COMMAND x1, 7 copies with retries); no copy queued while the umbilical was away is written; the router may still retry a command within its retry span (about 5 s)`. End-to-end retries of one command share its packet id and count once. When valve, actuator or flight commands were dropped, the operator also gets one notification naming only those, each as operator or automatic; the other drops are logged only. The report comes on the return, or every 10 s at most while the peer stays away and more commands were dropped. While the umbilical is connected nothing changes.

This transport carries network packets only. It does not relay camera/video traffic over the RFD link.

The configuration tool also supports this interface through CLI, TUI and Tk.
Run `python3 backend/tools/comms_config_gui.py --help` for options. TCP is the default. The backend uses the Pi’s existing Ethernet routing; no second Ethernet adapter or I²C link is required.

The gateway/Pico UART pair used by network qualification is 1,000,000 baud.
Both firmware ends must match. The RFD radio UART remains 115,200 baud. Full
network tests select the Pico1M build explicitly; set
`SEDS_FIRMWARE_SIM_PICO_BAUD=115200` only for a deliberate lower-capacity comparison.

The board network runners default to `pico_fi_discovery_to_uart` host links.
They supply a private UDP discovery port through `GS_FILL_PICO_DISCOVERY_PORT`
when `GS_SIMULATED_SERIAL_PTY=1`; the Pico model discovers GroundStation's
automatically selected TCP listener. This tests actual UDP discovery and TCP
framing against gateway UART firmware without involving I²C slots. Set
`SEDS_FIRMWARE_SIM_FILL_TRANSPORT=tcp` for a manual-address comparison using
`GS_FILL_PICO_TCP_ADDRESS`. The
I²C model supports both protocol versions; v2 retains a packet across header
peeks, partial reads and host reconnection until a full body is read.

For the single-Pico Ethernet deployment, build either automatic profile:

```sh
PICO_FI_UART_BAUD_RATE=1000000 python3 build.py --config pico-fi-gateway-ethernet.json --release
# Optional reverse role:
PICO_FI_UART_BAUD_RATE=1000000 python3 build.py --config pico-fi-gateway-ethernet-server.json --release
```

The build prints the UF2 path. These profiles connect the gateway-side Pico directly to the Pi's Ethernet LAN. Existing two-Pico profiles remain available for older deployments. Builds do not flash hardware or alter the Pi's network configuration.


## Automatic Pi Ethernet addressing

Native Linux root services provision DHCP plus IPv4 link-local on physical wired
interfaces before starting discovery. NetworkManager defaults are installed in
`/etc/NetworkManager/conf.d/90-groundstation-auto-<interface>.conf`; networkd
uses a drop-in for an existing DHCP profile. Wi-Fi, VPN and explicit static
profiles are preserved. Set `GS_ETHERNET_AUTOCONFIG=off` to opt out. Containers
and unprivileged processes leave host network configuration to the administrator.

Use `sudo python3 backend/tools/install_native_service.py` once if the existing
systemd service runs as an ordinary user. Thereafter pulling, rebuilding and
restarting the service is sufficient. Both TCP roles bind/discover using current
addresses and reconnect when the Pico migrates between link-local and DHCP.
The Ethernet cable must be connected; Wi-Fi connectivity alone does not power
or connect the gateway-side Ethernet interface.


## Bridge restart without a TCP close

A restarted or readdressed Pico may never close its previous TCP connection.
The GroundStation server continues accepting discovery-authorized peers while
that old connection is open. A valid PICOFI1 handshake replaces the old session;
a failed handshake leaves it operating. The new connection receives a new TX
generation and a fresh frame decoder, so an old partial frame cannot consume a
new session's first packet. TCP work remains outside the router thread.

The regression holds the original connection open with a partial frame, rejects
an invalid replacement, then reconnects a discovered Pico and verifies both
traffic directions without waiting for an old FIN. This failed before the
repair and passes afterward. Pico builds also use fresh oscillator entropy for
TCP state on every boot, retaining the same physical MAC and link-local identity.

## Firmware updates over the link

The station can update the Pico-Fi itself over this link, in both modes
(`B6 4F` update frames beside the `B5 4E` bridge data; Pico-Fi `OTA.md`):
upload a signed `.pfw` with `POST /api/firmware/flash/PICOFI`, then press
Install (`POST /api/firmware/targets/PICOFI/install`). Both are refused
whenever board OTA is. The link is down while the Pico swaps its firmware;
before it goes, the Valve and Actuator Boards must each confirm they are at
rest ([link-hold.md](backend/link-hold.md)).
See [firmware-update.md](backend/firmware-update.md#pico-fi-bridge-updates).

