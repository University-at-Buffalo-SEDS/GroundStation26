# Voice chat

Open `/radio` on the Ground Station's HTTPS origin, or select **Voice chat** in
the navigation menu. The embedded voice session stays mounted while you use
other dashboard pages. Sign in with an application Admin account, or an account with view access and explicit
**voice transmit** permission, then select **Join voice** and approve microphone
access. Anonymous users and ordinary viewers cannot join the transmitting channel.
They can listen through the audience program when a stream manager enables it.

## Grant permission to talk

Application admins inherit voice permission. Other accounts require an explicit
voice grant, including hardware operators and stream admins. In `backend/tools/users_config_gui.py`, check **Transmit Voice Chat** on
the account and save the configuration. From the Ground Station repository you
can also change just this permission for an existing user:

```sh
python3 backend/tools/users_config_gui.py --cli set-voice-permission USERNAME allow
```

Use `deny` to revoke it. With a custom users file, add `--file /path/to/users.json`
before the subcommand. The stored field is `permissions.voice_transmit` (default
false). The user must also have view access. Active connections recheck current
permission every second and disconnect when it is revoked or the account is disabled.
Changing this permission does not grant hardware-control or broadcast-management access.

## Include comms in the audience stream

In **Mission → Stream controls → Broadcast studio**, check **Include voice chat (VC)** under **Audience audio**, then select **Apply broadcast settings**. This
requires stream-manager/admin access and is off by default. Connected participants see a
notice when their audio is included in the broadcast.

In the audience program (including Streamer mode), voice chat plays with the camera
sound through one stream mute/volume control. Sound starts automatically when the
webview allows it; otherwise select **Unmute stream** once. There is no separate
voice chat join or enable control for viewers. Receive-only playback also works
on plain LAN HTTP; microphone transmission still requires HTTPS. The audience player never requests a microphone or opens a
transmit socket. Normal audience view permissions, including configured guest
viewing, apply; viewers do not need transmit permission.

The backend withholds audio for the configured video delay plus the program's
2.5-second playback margin. Short client buffering/network jitter can still cause
small alignment differences. It never substitutes live comms when the delayed
program is unavailable. Disabling the option clears the temporary audio buffer.
Only audio received while the option is enabled enters that buffer; private
conversation before enabling is not replayed. Restarting the backend also clears it.

This adds comms to the browser audience program. It does not mux voice into raw
camera MP4 archives or into standalone camera HLS URLs, and does not save a voice
recording. Audio is held only in a bounded in-memory delay buffer. (Voice chat
recording is a separate opt-in; see "Recording" below.)

### Stream voice levelling

Microphones differ by 20–30 dB (a headset next to the mouth, a laptop across
the table, a watch on a wrist), so the station levels each voice in the
stream's audio to about the same loudness. It is on by default.

- **What is levelled.** Every source that enters the stream's audio is its
  own speaker with its own level: each crew member, the RRLS radio (one
  speaker for everything the radio receives) and each programme commentary
  microphone. Levelling happens as a frame enters the stream's delay buffer
  (`backend/src/voice/normalize.rs`, called from `VoiceHub::capture_source`),
  per speaker and before any mix-level stage, so every later stream stage
  sees levelled voices.
- **What is not.** The voice chat itself is unchanged: participants hear
  each other as each microphone sent it (the call relays the frame before
  the stream copies it), and the radio bridge and the opt-in voice
  recording (below) get the frames as sent too. Levelling in the call would
  cost a per-listener processing step and change what operators are used
  to hearing; the stream is where mixed microphones meet an audience.
- **How.** Per 20 ms frame:
  - *Voice or noise.* A frame is voice when its RMS is at least -50 dBFS and
    6 dB over the speaker's noise floor. The floor follows the quietest
    frames at once, never below -56 dBFS (so digital silence from a mute,
    Opus DTX or a closed radio squelch does not leave it low), and
    otherwise rises 3 dB/s, so steady room, fan or wind
    noise on an open microphone stops counting as voice within seconds,
    while speech, with its pauses between syllables, keeps the floor low.
  - *Level.* Voice frames move the speaker's level, in dB: the first ten
    are averaged (no single frame sets it), then a 0.4 s attack and a 3 s
    release. A pop moves it about 1.5 dB, and a shouted second fades out of
    it again within a few seconds of normal speech.
  - *Gain.* The target level minus that level, held within ±18 dB. The
    gain is held through pauses for 250 ms after the last voice frame;
    after that it is never above 1 until the speaker talks again, so
    pauses, silence and noise-only microphones are not pumped up (noise
    gets at most the 18 dB cap until the floor learns it: about 2 s for a
    -44 dBFS fan, 1 s more per 3 dB louder). A new
    speaker starts at unity gain until it has spoken. Except where the
    limiter cuts it (below), the gain moves in a straight line across each
    frame.
- **No clipping.** A limiter keeps each speaker's peaks within its share of
  a -1 dBFS ceiling: the ceiling divided by the number of voices heard in
  the last second, and at most half of it for a single voice so a second
  voice fits (instant attack, 60 ms release, every sample clamped to the
  share). In a frame where the limiter cuts the gain the frame starts at
  the cut gain, so a loud onset is turned down rather than clipped. Only
  voice frames count as voices heard, so open microphones with noise do
  not shrink a talker's share. The stream page adds the voices' frames together, so their sum
  stays under full scale. With three or more voices the shares shrink when
  the newest voice's first frame arrives; the frames already queued from
  before can add up to more for that moment.
- **Bounded.** The state is a fixed table of 48 speakers (32 participants,
  4 commentary microphones, the radio and spares), no heap. A speaker's
  state is dropped when it leaves the call or commentary, after 30 s
  without a frame (checked on every frame; a speaker back after that starts
  afresh), or, if the table is full, the longest-silent speaker's is
  reused. When levelling is turned off, each speaker's next frame returns
  from its gain to unity in a straight line and its state is dropped; the
  rest go with the idle check. Nothing in the audio
  path allocates beyond the stream buffer's existing copy of the frame.
- **Settings.** Two station parameters in **Settings > Ground Station >
  Network**, card **Stream audio** (command permission, confirmed like the
  other station settings; [station-parameters.md](station-parameters.md)):
  `stream_voice_levelling` (on/off, served with `"control":"boolean"` and
  the choices On = 1 / Off = 0; default On) and `stream_voice_level_dbfs`
  (the target, -30 to -12 dBFS short-term RMS, default -20, which sits well
  next to camera sound). A change applies to the next frame. Off: the stream
  carries each voice exactly as sent.
- **CPU.** Measured 2026-12-27 on the development workstation (AMD Ryzen 9
  7900X), release build (thin LTO: the fat-LTO link did not fit the build
  machine's memory limit that day), `normalize_cost` (below):

  | Speakers at once | Host, per 20 ms | Share of one host core | Pi 5 estimate (×3.5) |
  | --- | --- | --- | --- |
  | 1 | 1.1 µs | 0.006 % | ≈ 4 µs (0.02 %) |
  | 8 | 9.5 µs | 0.05 % | ≈ 33 µs (0.17 %) |
  | 24 | 28 µs | 0.14 % | ≈ 98 µs (0.5 %) |

  The Pi 5 column uses the same ×3.5 single-core factor as "Bandwidth and
  CPU" below; it was not measured on a Pi (a Pi 4, about ×8, would need
  about 0.2 ms per 20 ms for 24 speakers, 1 % of one core). About 1.2 µs per
  speaker frame, linear in speakers; the figures include copying each frame
  into the work buffer. The stream normally carries at
  most four crew talkers (the talk floor), the radio and four commentary
  microphones, so 24 is well past the real worst case.

  ```sh
  cargo test -p groundstation_backend --release normalize_cost -- --ignored --nocapture
  ```

The default is **push to talk**: hold the button or Space while the voice page has
focus. Space does not activate while typing or using another control. Release,
window blur, and hiding the page release push-to-talk. **Open mic** allows a
continuous call. **Mic off · listen only** stops transmission while keeping incoming audio connected. **Mute microphone** overrides either transmitting mode. **Leave voice**, sign
out, a disconnected microphone, or a lost server connection releases capture.
A lost connection is rejoined automatically while the app runs (see
"Rejoining" below); nothing rejoins after the app is relaunched.

Select the microphone before joining; leave and rejoin to change it. Device names
may remain hidden until the browser grants permission. Microphone gain is 0–200%;
speaker volume is 0–150%. Browser echo cancellation is requested. **Noise suppression** can be turned on or off before joining or during a call when the browser/device supports it; unsupported devices show the control disabled. Changing transmit mode or suppressing noise does not grant new permissions; headphones remain useful. The input meter shows the enabled microphone
level. The roster indicates whose microphone is open, not a speech detector.

### Voice levels in the stream

Under **Audience audio** the broadcast studio has **Voice chat level in the
stream** and **Commentary level in the stream** (whole dB, -24 to +12; 0 leaves
the audio as it is). Any role that manages the stream can set them; they are
saved with the broadcast settings (`broadcast.comms_audio_gain_db`,
`broadcast.commentary_audio_gain_db`; the station refuses values outside the
range with 400) and each change writes a station message ("Stream audio: ada set
the voice chat level in the stream to -6 dB (was +0 dB)"). The gain is the last
stage of the programme audio, applied to each frame as it is released
(`backend/src/voice/stream_gain.rs`), after anything done to a speaker's frames
before it, so a change applies at once, also to audio already in the delay
buffer. Each sample is scaled and then soft clipped on its own: up to 3/4 of
full scale it is scaled as it is, above that it bends smoothly towards full
scale and never reaches it, so loud audio is never hard clipped or wrapped. The
soft clip keeps no state per listener and depends on nothing but the sample, so
there is no gain step at a frame boundary. The crew's own call,
the radio relay and the voice recordings are not changed.

### Deafen the stream

An application administrator can cut crew and radio audio out of the public
programme for a private conversation: **Deafen the stream** under **Audience
audio** (only administrators see the button; every stream manager sees the
notice "Crew audio is off in the stream: an admin deafened the stream (ada)").
While it is on:

- No programme audio listener gets crew or radio frames: signed in, anonymous
  and the OBS key alike, administrators included. Commentary still plays.
  Programme audio batches carry `"stream_deafened":{"message":…}`, which the
  programme page shows in place of "Voice chat included".
- Crew and radio audio do not enter the programme's delay buffer, and turning it
  on drops the crew and radio audio already waiting there, so what was said in
  the seconds before the cut never airs. (A repeated request while it is on
  drops nothing.)
- A replay bundle with recorded voice chat (`?voice=1`) is refused (403) to
  everyone. Until the stored state has been read (just after a station
  start, or while the auth database cannot be read), such a bundle is refused
  too (fails closed), but with "Recorded voice chat is not available yet: the
  station has not read the stream deafen state. Try again shortly." rather
  than as deafened by an admin.
- The crew's own call and the voice recordings are not changed.

It is kept in the auth database (`voice_stream_cut`) and survives a station
restart: a private conversation never goes public because the station
restarted. While the stored state cannot be read, crew audio stays cut (fails
closed) and the studio says so. If the database refuses the write, the change
is in force but the request fails (503 with `"saved": false` and an `error`:
"The stream is deafened now, but the station could not save it: after a
station restart crew audio would be back in the stream…"), the studio shows it
as an alert to every stream manager (`GET` carries `"saved": false` and
`unsaved`), and the audit row ends with "not saved". A restore that could not
be saved fails safe (a restart deafens the stream again) and is reported the
same way. The text follows what the database actually holds, which is what a
restart would do: a deafen not saved while an earlier deafen is still stored
says the stream stays deafened after a restart, and a restore not saved when
the deafen itself was never saved says crew audio stays in the stream after a
restart. The same request again retries the write.

The audio paths never wait on the database: each crew or radio frame and each
programme audio poll reads the state in memory, and while it is not loaded yet
they treat crew audio as cut and start a load in the background (one at a
time). After a failed load, the next attempt is a second later whoever asks
(voice connections, moderation requests, programme polls, `/api/voice/status`,
the audio paths' background load), all on one retry clock, so a broken or
locked auth database is not read by every request and is retried about once a
second. Each change writes a station message ("Voice
moderation: ada deafened the stream (crew and radio audio off in the
programme)", "… restored crew audio to the stream") and refusals are audited as
moderation refusals are; requests share the moderation request budget.
`GET /api/voice/stream-deafen` (stream managers and administrators):
`{"deafened","readable","saved","can_change","by"?,"since_ms"?,"message"?,"unsaved"?}`;
`stream_deafened` in `GET /api/voice/status` is public: anyone who may view the
station (anonymous viewing included) can see whether the stream is deafened,
not who did it;
`POST /api/voice/stream-deafen` `{"deafened": bool}` (administrators; 401
anonymous, 403 others, 429 past the budget, 503 while the state cannot be read
or when the change could not be saved, see above):
`{"ok","deafened","changed","saved","summary","error"?}`. Not a per-account deafen: that
one is in "Moderation" below. This decides only which audio frames reach the
programme; it has no path to commands, ABORT or Launch.

## Rejoining

The voice page remembers, in memory only, whether you are in the call and
how: transmit mode, **Mute microphone**, the microphone and noise
suppression. It is kept per station (the page runs on the station's
origin, and the app's dashboard keeps a copy per station address so a
reloaded voice frame rejoins too).

- **A dropped connection rejoins by itself** with the same mode, mute and
  microphone, in the foreground or the background: walking out of and back
  into Wi-Fi range, a network switch, a station restart or the app's link
  to the station. Push to talk is never pressed for you; an open mic that
  was unmuted is open again. The microphone is released while away and
  opens again only once the station admits the connection.
- Attempts start at once when the app's link to the station comes back,
  on the browser's `online` event and when the page returns; otherwise after
  1, 2, 4 … 30 s. While the app reports its link down nothing is tried.
- **Leave voice**, signing out, a kick, a microphone that is unplugged or no
  longer listed (it is not swapped for another) end it: nothing rejoins.
- **A relaunched app joins nothing.** The intent is never written to
  storage.

A rejoin sends `"rejoin": true` in `auth`, so the station can refuse it
after a kick (below). Both kinds send `"wait": true`.

## Full call

When the call is full a client that sent `"wait": true` (the voice page,
for a fresh Join and a rejoin alike) stays connected and receives
`{"type":"waiting","reason":"full","participants":24,"max_participants":24,"message":"Voice call is full (24/24)"}`;
the page shows it and keeps its intent. Nothing more is sent either way
while the call stays full. When anyone leaves (or is removed) the station
wakes the waiting connections and admits one on the same socket with the
usual `joined`: no polling and no second connection. At most
`max_participants` connections wait for a place, and at most four of one
account (a phone, a watch, a browser and one spare). Connections waiting for
their account's disable to end wait in a pool of their own (16), so they
never take places from people waiting for a full call. Past that, and for clients without
`wait` (watches, older pages), the refusal is unchanged:
`{"type":"error","code":"full","message":"Voice channel is full (N participants)","participants":N,"max_participants":N}`.
Waiting connections ping every ten seconds like joined ones.

## Moderation

Application administrators can act on other participants from the voice
page's roster (the controls appear only for an administrator; nobody else
sees them). The station enforces each action; none is a client flag.

| Action | What the station does | What the participant sees |
| --- | --- | --- |
| **Mute** / Unmute | Drops the account's audio and refuses its floor requests (it never goes on air), on every session of that account, including a later rejoin. | "Muted by an admin"; Mute and push to talk are unavailable until an administrator unmutes. |
| **Deafen** / Undeafen | Sends the account no voice or radio audio. | "Deafened by an admin · you hear nothing". |
| **Remove from call** (kick) | Removes that session (and the watch it linked) at once, and refuses that session's *automatic* rejoins, and every join from its watch, until the session joins again by hand (at most an hour). A kick is not a ban. | "Removed from the call by an admin"; the page does not rejoin. |
| **Disable voice** for 5, 10, 30 or 60 min (1–1440 over the API) | Removes every session of the account and refuses it until the time ends or an administrator lifts it. A page waiting at the station is admitted the moment it ends (a timer at the station, not polling). | "Voice disabled for 10 min by an admin"; the page keeps its intent and rejoins when it ends. |

**Beyond the call.** The same account state also applies where the station
carries audio outside the call, with the same exemption for administrators,
the same expiry and the same audit rows (the action's row, as above):

- *Programme commentary* (`/api/program/commentary/ws`, the studio audio
  desk). A muted account stays connected, but the station drops every frame
  it sends from the moment of the mute (each frame is checked), and the
  socket gets the call's `{"type":"moderation","muted":true,...}` notice on
  admission and within a second of a change. A disabled account is not
  admitted: the socket gets `{"type":"waiting","reason":"disabled",
  "remaining_ms":…,"message":"Voice disabled for 10 min by an admin"}`,
  holds no commentary place (it waits in the disabled pool, as the call's
  waiting pages do), and gets `joined` again within a second of the disable
  ending or being lifted. A disable while connected drops frames at once
  and moves the socket back to waiting. Kick does not reach commentary.
- *The stream's audio* (`/api/media-assets/program/audio`). A deafened
  account gets no crew or radio frames in its batches; commentary frames
  still arrive and the cursor still advances, and the batch carries
  `"moderation":{"deafened":true,"message":"Deafened by an admin · crew audio
  is off in the stream"}`. The OBS programme key and anonymous viewing are
  not accounts and are not moderated.
- *Recorded voice chat in a replay bundle* (`?voice=1`): refused (403) to a
  deafened account (`docs/backend/replay-bundle.md`).

Both fail closed: while the stored moderation cannot be read, commentary
refuses anyone but an administrator (`"code":"moderation_unavailable"`,
"Voice moderation cannot be read now; commentary is off until it can"), and
the stream and bundles withhold crew audio from anyone but an administrator.
If the accounts file cannot be read, an account is treated as not an
administrator (its state applies).

Administrators in the call see the disabled accounts with their remaining
time (`moderation_list`, sent on each change and once a second while any
account is disabled) and **Lift** to end one early. Mute, deafen and
disable belong to the account, kick to the session. Mutes, deafens and
disables (with the disable's absolute end) are kept in the station's auth
database (`voice_moderation`) and survive a station restart; a disable
that ended while the station was down is pruned when it starts and does not
come back. The Pi has no real-time clock, so a stored disable is judged
against the station's corrected time (`absolute_time`: GPS, NTP, or held
after either) once it is synced. Until then a restored disable stays in
force (at most the longest disable, 24 h); its `moderation_list` entry
carries `"clock_synced": false`, `ends_at_ms` and a `note` ("ends at
2026-12-27 14:05 UTC (clock not yet synced)") for administrators, who can
lift it. When the clock syncs, an ended one is lifted and a running one
keeps its remaining time. Kick fences are kept in memory only. Administrators are not
moderated: an administrator cannot kick, mute, deafen or disable another
administrator (403 "Administrators cannot be moderated") or their own
account (400), and the page shows no controls on administrators' rows
(the roster's `admin`). Whether an account is an administrator comes from
the accounts file at join, so a watch linked to an administrator counts as
one too; a promotion or demotion applies within a second (an administrator's
mute, deafen or kick fence stops applying, and comes back on demotion). If
the accounts file cannot be read, moderation is refused (503) rather than
allowed. Lifting a disable, unmuting or undeafening stays possible on any
account. Accounts are matched without case, as at sign-in: `"user":"BOB"`
acts on `bob`, and lists show the accounts file's spelling. A stored disable
never lasts longer than the longest disable (24 h) when restored, so a
station clock behind at boot cannot stretch it. A server-muted participant
cannot switch the radio on either.

**Kick against rejoin.** A kicked page receives the `kicked` error before
its socket closes; the station sends that notice even when the connection
was busy sending audio. If the notice is lost anyway, the page's automatic
rejoin carries `"rejoin": true`, and the station answers it with the same
`kicked` error, so the page stops. A watch cannot say whether it is
rejoining, so for the same hour every join from a watch linked to the
kicked session (the station groups a phone session with its watches) is
refused with `kicked`, flag or not, even if the watch missed the notice.
Only a join by hand from the phone or browser of that session ends the
fence for its watches too. A client may name its device in `auth`
(`"device"`: 1–64 letters, digits, `-` or `_`; the app sends one id per run,
a browser page one per page): a kick then also fences that account on that
device, so a renewed session (a new token, so a new device group) cannot
rejoin automatically past it, while the account's other devices are not
held off. Watches do not retry `kicked` or `disabled`
refusals (no "full" in the text); they still retry a full call.

Every action is written to the station's messages and the log, like a
confirmed setting change ("Voice moderation: ada muted bob in voice chat"),
and refused attempts are too ("Voice moderation refused: …"): every one in
the log, one row per caller per minute in the messages, the next row
counting the ones in between. Rows never compete with the station's shared
database queue (telemetry, flight state, the recorder commands Launch
sends): they wait in a small buffer (32 rows; past that the oldest is
dropped with a log line) and are written only while that queue is at most
half full, as confirmed setting changes are. A repeated request that changes
nothing ("bob already muted") is logged but writes no second row. Each
caller has a budget of 10 requests at once, then one a second (429 past
it).
Moderation only decides which voice, commentary and stream audio frames are
relayed; it has no path to commands, ABORT or Launch.

`POST /api/voice/moderation` (administrators; anonymous callers 401 before
any work, others 403, both before the body is read; 429 past the request
budget):
`{"action":"kick|mute|unmute|deafen|undeafen|disable|enable","peer":ID}` or
`"user":"name"` instead of `peer` (an account not in the call: unmute,
undeafen, lift), and `"minutes"` for `disable` (default 10). 200
`{"ok":true,"summary":…}`; 400 for your own account, a kick without a
participant, minutes out of range or a body that is not this JSON; 404 when
the participant left or there is no such account; 503 when the accounts
file or the stored moderation cannot be read. Loading needs only reads: ended
disables are dropped in memory, and creating, upgrading and tidying the
table are best effort, so a database that has gone read-only (a remount, a
long-held write lock) still loads and enforces the stored state. While the
stored moderation cannot be read at all (a fault in the auth database,
which also holds the sessions) participants are admitted without it, with
an error in the log, and moderation is refused until it loads (tried again at
most once a second). When the
database refuses a write, the action still applies in memory until the
station restarts, and the response says so (`"saved": false`, and the
summary and audit row end with "not saved: …"). The table is created or
upgraded once per station run.
`GET /api/voice/moderation` (administrators) returns the
`moderation_list` body. `GET /api/voice/status` adds `can_moderate`.

## Connection and deployment

Voice runs over `/api/voice/ws` on the same HTTPS/WebSocket connection as the UI.
The backend relays audio between participants; it requires no separate voice
server, STUN/TURN configuration, MediaMTX, or radio hardware. The existing nginx
WebSocket proxy configuration covers this path. Browser microphone access requires
HTTPS or localhost; plain HTTP on a remote LAN IP will not work.

Participants must have an IP route to the Ground Station, through the LAN, an
existing long-distance data link, or a VPN. This feature does not itself provide
a radio link or extend network range. Backend relaying avoids direct browser-to-
browser NAT connectivity requirements. TCP congestion can still delay voice.

## Capacity and talk floor

One shared channel holds up to **32** authorized participants by default
(so a 24-person call fits with room to spare; the old hard limit of 12,
`MAX_PEERS`, is gone from `dev` but still in `main` until it is promoted),
and at most **4** of them are *on air* (forwarded) at once. Both are set on
the Ground Station service:

| Variable | Default | Range | Meaning |
| --- | --- | --- | --- |
| `GS_VOICE_MAX_PARTICIPANTS` | 32 | 2–128 | Joined participants (browsers, phones, watches, the broadcast studio's voice chat link). The next one is refused with `Voice channel is full (N participants)`; watches retry a full channel. |
| `GS_VOICE_MAX_TALKERS` | 4 | 1–8 | Talkers forwarded at once. Never more than the participant cap. |

Unset or unparsable values use the defaults; out-of-range values are
clamped. The backend logs the limits at start-up, and `joined` and
`GET /api/voice/status` report them (`max_participants`, `max_talkers`).
Audience listeners do not count.

### Why the old limit was 12

Before this change the cap was a hard-coded `MAX_PEERS = 12`. The relay
already forwarded through the station (no browser-to-browser mesh, no
per-listener re-encoding: Opus is decoded once per watch speaker and PCM is
encoded once per frame for Opus listeners), but **every participant could
transmit at once** (open mic) and every frame went to every other
participant. Browsers send PCM16, about 260 kbit/s per talker with framing,
so egress grew as talkers × listeners: 12 open mics already meant
12 × 11 × 260 kbit/s ≈ 34 Mbit/s, and 32 would have been ≈ 260 Mbit/s.
On top of that every participant's one-second status tick sent the full
roster to *every* participant, an N² message storm (32 peers: about 1,000
roster messages and 20 Mbit/s per second with nobody talking).

### The talk floor

The station now forwards only on-air talkers, so egress is bounded by
`max_talkers × listeners` regardless of how many people join. The rules
(`backend/src/voice/floor.rs`):

1. `{"type":"transmitting","enabled":true}` (push to talk pressed, or open
   mic) is a request for the floor. With a free slot it goes on air at once.
2. A talker on air keeps the floor while it asks for it; a newer request
   never interrupts it. Releasing push-to-talk frees the slot.
3. When the floor is full, requests wait in line: administrators first,
   then oldest first. The first waiter goes on air as soon as a slot frees.
4. **Quiet yield.** A talker on air whose audio has stayed below about
   −40 dBFS for 1.5 s gives its slot to a waiter (an open mic left on does
   not block the channel). It keeps its request and goes back on air when
   a slot frees.
5. **Administrator override.** An application administrator (for example
   the range safety officer's account) who asks when no slot is quiet takes
   the slot of the ordinary talker that has been on air longest. That
   talker returns to the line with `reason: "priority"`. Administrators are
   never overridden, except by the quiet yield. Losing the admin role takes
   effect at the next one-second recheck.

Audio from a participant that is not on air is dropped at the station. The
watch handoff (below) still applies first: a held phone cannot ask for the
floor. The radio bridge (RRLS) is a separate source and does not take a slot;
a talker's `radio` relay only carries audio while it is on air.

The station tells each participant its own state with
`{"type":"floor","state":"on_air"|"waiting"|"idle","reason":null|"priority"|"quiet","talkers":N,"max_talkers":K}`
whenever it changes, and the roster marks `transmitting` (on air) and
`waiting` for everyone. The roster is sent to everyone when anything
changes and to each participant once a second, so a dropped `floor` message
is repaired within a second. The voice chat page shows **Transmitting**
while on air and **Waiting for a free channel · 4 of 4 talking** while in
line, sends no audio while waiting, and lists people as *On air*, *Waiting
to talk* or *Listening*. Watches show **Waiting** on the push-to-talk
button.

### Bandwidth and CPU

Each listener receives one stream per on-air talker in its own codec:
PCM16 for browsers (≈ 260 kbit/s per talker with framing), Opus for
watches (≈ 27 kbit/s). Worst case with the defaults, four talkers and 31
PCM listeners, is 4 × 31 × 260 kbit/s ≈ 32 Mbit/s, the same as the old
12-person worst case; the usual case, one talker, is about 8 Mbit/s.
Plan Wi-Fi for about 1 Mbit/s per browser listener. The watch relay through
a phone carries at most four Opus streams (about 18 kB/s with base64).

#### Measurements behind the defaults

`voice::tests::voice_load_report` runs the station's voice routes on their
own four-thread runtime (a Raspberry Pi 5 has four cores) and drives bots
over loopback WebSockets: every fourth bot is an Opus (watch) client, all
ask for the floor, on-air bots send a 20 ms frame every 20 ms, halfway the
first talkers leave and waiters take over, then everyone leaves. CPU is the
station runtime's and SQLite workers' thread time (`/proc/self/task/*/schedstat`,
which includes their system calls); latency is talker send to listener
receive for PCM frames. Measured 2026-11-24 on the development workstation
(AMD Ryzen 9 7900X), release build, 20 s runs:

```sh
VOICE_LOAD_BOTS=32 VOICE_LOAD_TALKERS=4 VOICE_LOAD_SECONDS=20 \
cargo test -p groundstation_backend --release voice_load_report -- --ignored --nocapture
```

| Participants / talkers | Station CPU (host, one core) | Pi 5 estimate (×3.5) | Latency p50 / p99 | Station egress |
| --- | --- | --- | --- | --- |
| 12 / 12, everyone talking (old worst case)¹ | 6.9 % | ≈ 24 % of one core | 0.5 / 1.2 ms | 26 Mbit/s |
| 32 / 1 | 3.1 % | ≈ 11 % | 0.1 / 0.5 ms | 6 Mbit/s |
| **32 / 4 (defaults)** | **5.1 %** | **≈ 18 %** | **0.2 / 0.9 ms** | **23 Mbit/s** |
| 32 / 32, everyone talking (no floor)¹ | 33.7 % | ≈ 1.2 cores | 1.4 / 3.4 ms | 188 Mbit/s |
| 64 / 4 | 10.1 % | ≈ 35 % | 0.4 / 0.8 ms | 48 Mbit/s |
| 128 / 4 | 28.0 % | ≈ one core | 0.7 / 4.1 ms (max 60) | 99 Mbit/s |

¹ Everyone is on air from the start and leaves halfway, so these windows
are 10 s.

The Pi 5 column scales host CPU by 3.5, the ratio of single-core
benchmark scores between a 2.4 GHz Cortex-A76 and the 7900X; it was not
measured on a Pi. TLS adds AES-GCM over the egress (the Pi 5 has ARMv8
crypto instructions; 23 Mbit/s is about 3 MB/s, well under 1 % of a core),
and a real network interface adds driver work the loopback runs do not
include. Loopback latency shows the station adds well under a frame of
delay; the network and the clients' 40 ms playout buffer dominate.

**Why 32 and 4.** With the defaults the voice relay needs about a fifth of
one Pi 5 core (a twentieth of the four) and at most about 32 Mbit/s, the
same worst case as the old 12-person channel, leaving the telemetry, radio
and recording tasks their headroom and staying within what a field Wi-Fi
access point delivers. Without a talker cap, 32 open microphones would need
188 Mbit/s and more than a Pi core. Doubling participants doubles egress
(64: about 48 Mbit/s), so raise `GS_VOICE_MAX_PARTICIPANTS` only on a wired
or fast network; 128 needs about one Pi 5 core and 100 Mbit/s. Four talkers
cover crossing calls without letting the channel become a wall of sound;
each extra talker adds about 8 Mbit/s with 31 PCM listeners.

Voice is not recorded unless the deployment opts in (below). Watch audio
(below) is decoded into the same PCM16 pipeline as browser audio, so the
audience program buffer, the radio bridge and the recorder treat it exactly
like browser audio. HTTPS encrypts traffic in transit; the Ground Station
relays decoded PCM, so this is not end-to-end encryption between participants.
It grants no hardware command access.

## Watches

The Apple Watch and Wear OS companions join the same channel with a scoped
watch token (`docs/backend/watch-direct.md`): the phone asks for `"voice":
true` when issuing it, and the station grants voice only to an account with
the voice transmit permission, rechecked every second like a browser session.
Watches send Opus instead of PCM (about 24 kbit/s instead of 256 kbit/s per
speaker, which matters on watch LTE and Bluetooth). The station decodes each
Opus packet to one PCM16 frame for browsers, the program buffer and the radio
bridge, and encodes PCM speakers to Opus once per frame for Opus listeners
(libopus, 16 kHz mono, VoIP mode). Opus packets from a watch are forwarded to
other Opus listeners unchanged.

**One person's phone and watch never echo.** The station groups a phone
session with the watch whose token that session issued (the token row stores
the issuing session's fingerprint). Within a group no audio is relayed. While
the watch is joined and has not yielded (`{"type":"active","enabled":false}`),
every other member of its group is *held*: its microphone frames are ignored,
it receives no audio, `transmitting` is refused and it receives
`{"type":"handoff","held":true,"by":"watch"}`; the voice chat page then shows
that the watch has voice and switches open mic to listen-only. When the watch
leaves or yields, the held page receives `held:false` and listens again; its
microphone needs a new press. Other groups, including other people signed in
with the same shared account, are unaffected. Code: `backend/src/voice/pairing.rs`.

## Protocol

1. Upgrade `/api/voice/ws`; within five seconds send
   `{"type":"auth","token":"SESSION_TOKEN"}` (optionally `"codec":"opus"`;
   the default is `"pcm16"`). Tokens are sent inside the connection,
   not in URL query parameters. Invalid, expired, and anonymous sessions are rejected.
   Optional: `"rejoin": true` for an automatic rejoin, `"wait": true` to wait
   for a place (see "Rejoining" and "Full call") and `"device":"<id>"`, the
   client's device id for the kick fence (see "Kick against rejoin").
2. Receive `{"type":"joined","id":N,"sample_rate":16000,"codec":"pcm16","frame_samples":320,"device":"web","max_participants":32,"max_talkers":4,"can_moderate":false}`
   (or `waiting` first) and `roster` updates (`peers[]`: `id`, `name`, `transmitting` = on air, `waiting`, `device` = `web|watch`,
   `admin_muted`, `deafened`, `admin` = an administrator, not moderated). Your own moderation state arrives as
   `{"type":"moderation","muted":bool,"deafened":bool}` on join (when set) and on change;
   administrators also receive `moderation_list` (`disabled[]`: `user`, `remaining_ms`, `by`;
   `restricted[]`: `user`, `muted`, `deafened`). Refusals and removals are
   `{"type":"error","code":"full|kicked|disabled","message":…}` (`disabled` adds `remaining_ms`).
3. Send `{"type":"transmitting","enabled":true}` to ask for the floor, or `false` to release it.
   Send audio once `floor` says `on_air`; frames sent while waiting are dropped (see "The talk floor").
4. PCM16 client binary frames contain exactly 640 bytes: 320 little-endian signed PCM16
   samples; Opus clients send one packet (1–400 bytes) that decodes to exactly
   320 samples. Anything else closes the connection. Server binary frames prepend the authenticated sender's four-byte
   little-endian ID to the payload in the listener's codec. Clients cannot choose another sender ID.
   Watches may send `{"type":"active","enabled":…}`; held peers receive `handoff`.
5. Send `{"type":"ping"}` every ten seconds while idle. Accounts and sessions are
   rechecked every second; dead clients are removed after 40 seconds without
   messages. A socket closing removes its participant immediately.

Audio and control messages are rate-limited, and outgoing listener queues are
bounded. There are no persistent voice files or database tables.

`GET /api/voice/status` returns `can_transmit` and `broadcast_enabled` for a
view-authorized session. `broadcast.comms_audio_enabled` is persisted with the
existing revision-checked `POST /api/live_streams/control` settings.
`GET /api/media-assets/program/audio?ticket=PROGRAM_TICKET&after=CURSOR` is
receive-only: it returns `enabled`, `generation`, `cursor`, and delayed `frames`
(`id` and base64 `pcm`). The server chooses the release delay, not the viewer.
The page polls at 100 ms while listening; base64/HTTP overhead adds to the voice
bandwidth figures above. Audience listeners do not consume voice chat participant slots.

## Validation

Run backend tests and the audio processor tests:

```sh
cargo test -p groundstation_backend --no-default-features
(cd ui && node tests/station-voice_audio.cjs)
(cd ui && node tests/station-voice-floor_browser.mjs)   # Playwright; fake station socket
```

`voice::floor` unit tests cover the limits parsing and clamping, oldest-first
grants, hand-over on release, the quiet yield, the administrator override
and the cap for any mix of requests. `voice::tests::the_channel_cap_and_talk_floor_hold_for_thirty_two_participants`
joins 32 clients over real sockets, checks the 33rd is refused, and walks
the floor through waiting, release, override and quiet yield.
`voice::tests::thirty_two_bots_join_talk_and_leave_within_the_caps` is the
load test in the normal suite (32 bots, every fourth Opus, 4 s);
`voice_load_report` is the longer measurement run (see "Bandwidth and CPU").

`voice::normalize::tests` cover the stream voice levelling: a -36 dBFS
and a -8 dBFS talker land within 1.5 dB of each other and of the -20 dBFS
target after convergence; a shouted second followed by 30 s of normal
speech, and a single pop, do not hold the level; pauses with noise under
the gate are never raised; a -44 dBFS fan gets no lasting boost, also right after two seconds of
digital silence, and six such
open microphones leave a talker at the target; a loud onset after a quiet
talker is turned down with no clamped samples; one full-scale voice stays
under half the ceiling and three full-scale voices together never pass
-1 dBFS; leaving (`forget`, a crew socket closing, a commentary socket
closing in `voice::program::tests`), idling and switching off free the
state, which never exceeds 48 speakers; a speaker back after the idle time
starts afresh; switching off ramps back to unity; the call hears a quiet
microphone byte for byte as sent while the stream gets it at the target;
the radio and each commentary microphone are levelled as their own
speakers; and the station parameters switch it off and set the target.

`voice::moderation_tests` cover a full 24-person call (refusal text, a
waiting client admitted when a place frees, no traffic while it waits),
server mute (frames dropped, no floor, survives a rejoin, only an
administrator unmutes), deafen, the kick against an automatic rejoin (the
notice arrives while the kicked client streams audio, a raced rejoin is
refused, a join by hand is not), the linked watch held off after a kick
(refused with `kicked` with or without waiting, until the phone joins by
hand; a full call still refuses it with "full"), a disable (removal, the administrator's
remaining time, lifting it admits the waiter) and its expiry without
polling, administrators refused when they moderate each other (in the call
or by account name) and an administrator's watch shown and refused as one,
moderation refused when the accounts file is unreadable, an account named in
any case (and an unknown one refused), a promotion and demotion applied at
the next tick, every action and refusal audited with a busy database queue,
authorization before the body, a flood of refused requests (rate limited,
one collapsed row, the database queue never past half full and a recorder
command not delayed), a table from before the `name` column upgraded, a database refusing
writes (the stored mute still loaded and enforced, an action applied in
memory and reported not saved), four
waiting connections per account, a
failed first load of the stored state tried again, the default cap of 32,
and a station restart (mute, deafen and the disable
with its original end kept, a lift kept, a disable that ended during the
downtime gone while the mute stays); `voice::moderation::unit` the state
rules (a restored disable capped at 24 h, the request budget and the
collapsed refusal rows). In the frontend,
`tests/station-voice-rejoin_browser.mjs` checks the page's rejoin, full,
kick, disable, mute and administrator controls against a fake socket.

`voice::tests` also include a fake watch client: it joins over a real socket with
a watch token and Opus next to a PCM browser client, and checks both hear each
other, that watch audio reaches the program buffer, the phone/watch handoff,
and that a token without the voice grant (or an account without voice
permission) is refused.

For the optional browser test, start the existing isolated media fixture (no
hardware tasks or MediaMTX are started):

```sh
GS_MEDIA_TEST_DIR=/tmp/gs-voice-fixture \
GS_STAGE_MODELS_DIR=/tmp/gs-voice-fixture/models \
GS_VIDEO_RECORDINGS_DIR=/tmp/gs-voice-fixture/recordings \
cargo test -p groundstation_backend media::tests::serve_synthetic_media -- --ignored --nocapture
```

Create an MP4 fixture under
`/tmp/gs-voice-fixture/recordings/test_camera/2026-09-17_12-00-00-000001.mp4`
(any short H.264/AAC clip works, for example
`ffmpeg -f lavfi -i testsrc2=size=320x240:rate=15 -f lavfi -i sine=frequency=440 -t 4 -c:v libx264 -pix_fmt yuv420p -c:a aac <path>`;
the archive tests fail without it), wait
at least five seconds for its modification time to settle, then run
`(cd ui && node tests/station-voice_browser.mjs)` with Playwright installed. `PLAYWRIGHT_MODULE` can
point to its `index.mjs`; `CHROME_BINARY` can select an installed Chrome executable.
The test uses fake microphones and synthetic fixture sessions. Never run this
fixture as a production service. Stop the fixture after testing.


To check the buffered player independently of a station, install Playwright and
FFmpeg and run `(cd ui && node tests/station-program_browser.mjs)`. `PLAYWRIGHT_MODULE` and
`CHROME_BINARY` select an existing Playwright installation and Chrome binary.
The test generates temporary H.264/fMP4 segments and intercepts fixture requests;
it starts no MediaMTX instance or hardware tasks. It checks advancing playback,
portrait layout, the always-visible status-bar diagram, camera loss, delay changes,
and unified audience sound without microphone access or AudioWorklet support.

Application administrators inherit voice transmit and stream management access, including existing sessions. Other roles still need an explicit voice transmit grant. Joining reports audio, permission and connection progress beside the Join button; failed startup releases the microphone and permits retry.

An expired session or a failed access request is reported separately from a voice
permission denial. Voice capability responses are not cached. A username such as
`admin` or hardware-command access does not itself grant the application `admin`
role. The SSH terminal tool in `docs/application-administration.md` can inspect
and change roles without a graphical desktop.

## Recording

Voice chat recording is off by default. Set `GS_VOICE_RECORDINGS_DIR` on the
Ground Station service to turn it on. Tell the team before you do.

When it is on, `backend/src/voice/recorder.rs` writes every voice chat and radio
frame the station relays:

- **Files.** One file per transmission per speaker,
  `<dir>/<stream>/<start_ms>-<speaker>.wav`. `stream` is `crew` (browser and
  watch push-to-talk) or `radio` (the RRLS bridge), and `start_ms` is the
  Unix time of the first frame. The audio is 16 kHz mono PCM16 WAV, about
  1.9 MB per minute of speech.
- **Bursts.** A transmission ends after one second without frames, or after
  ten minutes. Shorter gaps are written as silence so the file keeps real
  time.
- **Commentary.** Programme commentary is not recorded.
- **No effect on live voice.** Frames go through a bounded queue
  (`try_send`, 500 frames) to one writer thread that does all file I/O. A
  full queue or a disk error drops audio from the recording, never from the
  live channel.
- **Retention.** Files are kept until removed, as camera recordings are.
  There is no quota.

Replay bundles include the bursts that overlap a recording with `?voice=1`.
This needs the voice permission (`replay-bundle.md`, "Recorded media").

