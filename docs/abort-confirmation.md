# Abort delivery and confirmation under radio loss

How an operator Abort reaches the AV bay (FC, RF, PB) over the radio, and how
the station learns, board by board, that it took effect. The umbilical boards
(AB, VB, GB, DAQ) are on wired links and confirm within tens of milliseconds.

## Stages the operator sees

`/api/board_abort` carries `abort_progress` while the station is Aborted
(backend `abort_progress.rs`; the UI's Errors tab shows it as the Abort
progress card):

| Stage | Meaning |
| --- | --- |
| sent | The SDK took the operator Abort (the press). Times are ms after it. |
| acknowledged | The board reported an Abort latch that is not tied to this press (its plain Abort push, nonce 0). It shows the board Aborted, but it could be an earlier latch. |
| confirmed | The board's own report tied to this press: its Abort push echoing the stamp of one of this Abort's Aborted FLIGHT_STATE writes (`confirmed_by: "board_report"`), or its reply to a query sent after the press that reads the Abort (`"readback"`). |

Nothing else confirms: a push with another stamp, a reply to a query asked
before the press, the SDK's delivery receipt or the station's own state never
show a board confirmed. The UI shows a board confirmed only when the station's
stage is `confirmed` with its time.

## Delivery (station to AV bay)

* The ABORT and the station's Aborted FLIGHT_STATE go out at the press, ahead
  of the turn gate. FC latches from the ABORT; RF and PB from the
  FLIGHT_STATE. FLIGHT_STATE keeps its data priority: scheduled above all data
  (tried), AB and VB latched an Abort at Launch in 2 of about 15 ground-test
  runs, possibly because the Launch write overtook their valve commands.
* Until every AV-bay board shows the Abort (or PILOT has opened, see below), a copy of the ABORT goes in every
  heard gap after RF's burst (sticky gap copies, `comms/air_turn.rs`), and each
  copy carries the station's owed Aborted FLIGHT_STATE in the same write, as
  the SDK wrote it (with its reliable header). At 0 % loss RF and PB once
  waited 35 s for it while readback queries sent at the press held the SDK's
  first write; the AV-bay queries now start 600 ms after the press. A copy built from the station's own
  value instead (no reliable header) reached RF first, and RF then took the
  SDK's write as a repeat and relayed nothing to PB and FC for 1-4 s.
* RF puts the Aborted FLIGHT_STATE it applies on CAN at once, in the control
  band, for PB and FC (RFBoard26 `telemetry_forward_aborted_flight_state`).
  Its router's own relay of that network variable came 1.0-3.6 s later while
  the thrust stream ran (CAN trace), and PB takes the Abort only from it.
* After a radio outage the primary asks for the RRLS relay (3 s without a
  direct AV-bay frame) and sends nothing direct until direct frames have been
  continuous for 7.8 s. While an operator Abort is unconfirmed it now takes the
  direct path back at the first direct AV-bay frame: with no RRLS on the air
  the Abort's copies and readback otherwise stopped for those 7.8 s, and a
  4 s cut around the press put the AV bay's confirmation at 12 s.
* The boards act on the first copy and ignore the rest (FC's manual-stop latch
  and the FLIGHT_STATE cache are idempotent; the SDK drops duplicate packet
  IDs).

## The ABORT's stamp: one per press (A20)

The boards key an operator ABORT on its SEDSnet header stamp (epoch and
milliseconds): a copy of the press that latched the current Abort only
re-asserts the stop, and a copy stamped before a completed Reset is
acknowledged and retired (it does not abort again). A header stamp of 0, or
one below 2020 (an uptime), keys nothing and acts in full.

* A known-UTC ABORT (`SEDS_MANUAL_ABORT_V1:K`) carries its original stamp.
* An untimed ABORT (`SEDS_MANUAL_ABORT_V1:`: an RRLS, a secondary-origin
  Stop, or no proven original UTC) carries the station's network stamp read
  when the press is first frozen (`manual_abort_utc::untimed_header_sample`,
  `ManualAbortIntent` `Claim::freeze_wire`). Every copy of that press keeps
  it, with its epoch, also after a network clock step: SDK retries, refused
  publications retried, the station's re-sends (rows 1 and 23 of
  [station-command-repeats.md](station-command-repeats.md)), the unrouted
  radio injection, the sticky gap copies and the RRLS repeat (copies of the
  written frame).
* Each new press gets a strictly newer stamp than every earlier press of the
  station (untimed or known): two presses in the same millisecond are 1 ms
  apart, never equal. A known original not newer than the last untimed stamp
  goes untimed with a newer one.
* A board's floor is the header stamp of the RECOVER of the Reset it
  completed. The stamp is used only on the primary, and only while this
  station's own completed recovery cohort proves which floor the boards
  hold: the journal's verified, published cohort (`manual_utc_key`) and its
  live proof (`manual_utc_proof`: fresh QUERY rows from AB, VB and FC that
  name this station as their last Reset's issuer, with the cohort's boots
  and epochs not behind it). The stamp must also be network UTC in a time
  base not behind the network's (`newest_seen_epoch`), strictly newer than
  the cohort's Reset boundary, and not past the journal's durable manual UTC
  ceiling. Otherwise the header stays 0 and every board acts on the ABORT in
  full, as before. That covers no network UTC, an uptime, no time sync, a
  busy journal or recovery state, a fresh, lost or replaced journal, a
  recovery that finished without publishing (its marker is gone), a Reset
  issued by another station, and a board power-cycled since the cohort.
* An RRLS issues no Reset and holds no proof of the boards' floors (the
  primary's cohort is not mirrored to it), so its untimed ABORT always keeps
  header 0 and acts in full on every board, as before A20. A late copy of
  an RRLS ABORT can still re-abort after a Reset.
* The ceiling is the bound every later Reset boundary is chosen above
  (`retained_boundary`). The manual UTC service reserves it about 2 s ahead
  while the cohort's proof holds. Keeping the header at or below it means a
  Reset issued later, even after a restart on a clock that went back, lands
  above every header this station sent. A header past it, for example right
  after a network clock step into a newer epoch and before the reservation
  follows, goes out as 0.
* The floor and the header are both stamped by this station's own clock
  and compared in its time base (epochs only grow and a node never steps
  back inside one), so the boards' clock offset plays no part. Where stamps
  from two clocks would be compared, as an RRLS stamping its own presses
  against the primary's Resets would, "synced" has to mean an offset far
  smaller than the shortest time from a Reset to the next ABORT press.
  Without that, a genuine press could fall below the floor. This is one
  more reason the RRLS keeps header 0.

When and how often an ABORT is sent does not change, nor its admission: only
the untimed ABORT's header stamp. Its frame grows by 5 B (the timestamp
varint) and stays 1 B shorter than the known-UTC ABORT with the same stamp,
which the radio budgets already cover
(`abort_frame_size_tests::a_stamped_untimed_abort_is_never_larger_than_a_known_utc_abort`).

## No repeats once PILOT has opened

Rylan (to-do 774/358): "once pilot triggers it should drop pending aborts
since the motor will keep burning once pilot opens and aborting will only
cause the fc to not trigger chutes." And: "manual abort should always get
sent to all boards in any state".

PILOT counts as open only on evidence (`backend/src/abort_after_pilot.rs`):

* the Valve Board's PILOT-open report, or
* the flight computer reporting a flight phase (Ascent to Reefing, InFlight),

received in a station state after Launch (Launch, flight, Landed,
Recovery), after a Launch this station process admitted. While the station
reads Aborted only the VB's report counts: an ABORT pressed at T-1 that the
VB did not get in time does not keep PILOT shut, and once the VB reports
PILOT open the repeats stop, so they cannot keep the FC from firing the
parachutes. An FC that missed the ABORT can report flight while PILOT stayed
shut, so its phase is no evidence while Aborted. The FC's phase is never
evidence when its flight comes from a replay: the integrated ground test,
HITL with the replay on, or an FC reporting it replays (the replayed
liftoff comes at about Launch + 10 s whether PILOT opened or not); there
only the VB's report counts. Until such evidence arrives an
Abort keeps every repeat. In HITL an FC flight phase counts only after the
FC was seen out of flight after the Launch lock (a bench FC can sit in
Ascent); the VB's report counts as it is. A repeated report keeps the first
report's time. The station's launch clock is never evidence: an Abort does
not stop it, its T0 comes from the station's own admission (also when the
Valve Board never took Launch), and it is restored after a restart. A Launch
lock restored from the journal is not this process's attempt, and the
evidence lives in RAM only, so it never survives a restart. A flight
computer on the bench or in HITL reporting flight with no admitted Launch
does not count.

It ends with the attempt:

* the station back in Startup, Idle, a fill phase or Armed (a test fire
  rewound to safing, Recover to Idle, Reset all boards);
* the Launch lock released or replaced (Reset all boards, an undone Launch,
  a newer attempt);
* a T-clock reset;
* in test fire and the integrated ground test (decided when the evidence
  arrived, not by the mode now), also the longest planned burn (20 s) after
  the first evidence: the stand's safing Aborts repeat again, and a repeated
  report does not reopen it.

Any read that would wait (the launch journal's lock is held across disk
writes) keeps the previous answer: before PILOT that is "not open", so a
busy disk never suppresses a repeat, and once open a busy read does not
bring the repeats back.

After a real flight the evidence lasts through Landed and Recovery, until
one of the ends above: a safing ABORT after landing reaches every board
(at most one further send per board) and is not repeated. The
station reads it every 100 ms and before each operator Abort is published;
nothing on the Launch path changes.

When PILOT opens:

* the repeats of an earlier operator press stop for good (a recovery cannot
  resume them): no repeated ABORT, no ABORT written straight onto the radio,
  no sticky copies and no Aborted FLIGHT_STATE re-send. The press itself is
  never dropped (Rylan: "a manual abort should always go through"): it is
  kept for the one further delivery below, so a board it never reached (the
  AV bay unrouted at T-0.5) still gets it once. A press a recovery paused
  is kept the same way and resumes as such if the recovery resets nothing.
  Automatic ABORTs get no further send;
* the radio drops its queued copies: the sticky ABORT gap copies, the
  FLIGHT_STATE=15 that rides them and the early FLIGHT_STATE=15 copies; a
  standby RRLS drops its repeat;
* the station's own pending automatic Aborted FLIGHT_STATE write is
  completed, so SEDSnet sends it no more (an operator press's write is
  kept: it is PB's only path to that Abort);
* no Aborted FLIGHT_STATE is sent again (the copy of a write dropped behind
  an exhausted one, the settle copy).

An operator ABORT pressed while PILOT is open still reaches every board
(Rylan: "manual abort should always get sent to all boards in any state").
It goes out with SEDSnet's own reliable delivery. Then, per board, the
station tracks delivery, not route (`manual_abort_resend` `once_per_board`):
a board that acknowledged the ABORT or reads Aborted is done; a board still
owed it with no pending ABORT naming it (SEDSnet's retries ran out, it was
never named as an owner, or it was away) is sent it exactly once more: at
once when it returns from away, otherwise one delivery span plus a readback
round after the last send, and only once an ABORT would be addressed to it
(SEDSnet's detailed topology lists it with an ABORT endpoint). An
acknowledgement is read only from this press's own ABORTs (the press and
its own sends, by packet id): a board left one of them while it was still
pending, or one completed before running out of retries. A row that runs
out is removed whole, so its owners are not acknowledged, and another
ABORT's row (an automatic Abort, a re-queue frozen without an away board)
says nothing about this press. Acknowledgements seen before PILOT carry
over. A further send counts for a board only on this press's own evidence
(one of its own rows names the board, the board acknowledged one of them,
or it reads Aborted); another ABORT's traffic on the same side does not
count, so a board the send was not addressed to is still owed its copy.

A board acknowledges on the umbilical within a few milliseconds, before
the next 100 ms pass: each own send's owners are read right after it is
transmitted, so such a board is still seen leaving its row, whatever its
readback does. A board heard again after being away is given one readback
round (3 s) first. An operator ABORT its side held while it was away is
written on its return; the radio worker reports that write, and it is the
copy of every board the ABORT named behind that side, whatever the
readback does.

"Once" means once delivered: if the further send named the board but
SEDSnet's retries ran out before it acknowledged, it is sent once more when
the board is heard and ready, and never again. The press stays armed while
SEDSnet is still delivering that send.

PB takes an Abort only from FLIGHT_STATE: its one copy is the Aborted
FLIGHT_STATE, also when RF and FC already have the ABORT. Once PILOT is
open every other Aborted FLIGHT_STATE re-send stays dropped; this operator
follow-up is the one exception.

The station's own "Launch only partly delivered" Abort goes through the
same dispatch but is tagged automatic (Rylan, msg472): before PILOT it is
sent and repeated exactly as an operator press; once PILOT is open it gets
no further copy and no FLIGHT_STATE exemption.

The press is bounded: a board owed its copy that no ABORT is addressed to
for 30 s of continuous known presence (it lists no ABORT endpoint) is given
up, and so is a board every further send to which went nowhere (three
times). Time away does not count, and nothing is given up while presence
is unknown (a busy status read, or an RRLS, which has no local presence).
A board heard again after being away starts fresh: a given-up board is
owed again. PB's copy counts only when the Aborted FLIGHT_STATE was
actually sent. While a FLIGHT_STATE row is pending it waits (that row ends
within SEDSnet's 4.8 s); a send SEDSnet refuses is tried at most once a
second, the first refusal logged, and given up 30 s after the first
refusal (any other outcome, or PB away, starts the count again), and in
any case 120 s after the press's first refusal (never restarted), so a PB
that flaps away and back still ends the press. PB is never re-delivered after an ABORT row that named it ran
out: its one copy is the FLIGHT_STATE, at most one per press. The Aborted FLIGHT_STATE follows such a send once for
the AV bay. That is at most one further send per board, never a repeat: no
raw radio copy, no gap or sticky copies. One known window remains: the
owners of each of the press's ABORTs are read just after the transmit, so
an acknowledgement taken in between is missed and that board reads as
never acknowledged. Its readback, or the bounded further send, then
decides (at most one duplicate copy). SEDSnet reports no owners at
transmit, and the boards an ABORT would be addressed to are no stand-in
(it keeps at most four ABORT owners), so this is documented, not closed. A press made before PILOT that had
not reached a board when PILOT opened is handled the same way.

The ground boards (AB, VB, GW, DAQ) have only SEDSnet's delivery otherwise.
For an operator press in every state, a ground board that did not get it
(away past SEDSnet's 4.8 s, for example during post-landing safing) gets the
same one further send when it returns.

SEDSnet does not let the station cancel an ABORT it already took
(`complete_reliable` refuses ABORT), so an ABORT sent before PILOT opened
keeps SEDSnet's own retries until every owner acknowledges it or its 4.8 s
window ends.

Open for Rylan (not built): whether the flight computer should ignore ABORT
once it is in Ascent.

## Confirmation (AV bay to station)

* **Stamped Abort push.** A board that latches pushes one Abort-latched
  BOARD_STATE_STATUS. Its nonce, 0 before, is now the timestamp of the
  station's Aborted FLIGHT_STATE write it holds (FC, RF and PB all take it;
  it rides every ABORT copy). The station records the stamps of this press's
  Aborted FLIGHT_STATE writes (cleared at the next press) and takes a push
  echoing one of them as that board's confirmation. FC, which latches from
  the ABORT too, pushes once more when the stamp arrives after its first push.
  FC and PB re-push while every try is lost, for 5 s; RF, which cannot tell
  whether the station heard its own push, pushes again every 600 ms, six
  times. A stamped push of
  another Abort still shows the latch, like a plain push.
  AB, VB and FC also hold their latch while they apply a recovery and say so
  in their PENDING reply. The PENDING reply to the station's running recover
  request (same nonce, boot and abort epoch) is progress, not an Abort; an
  Abort that interrupts the recovery advances the epoch and is shown.
* **RF repeats statuses while Aborted.** Every BOARD_STATE_STATUS RF puts on
  the radio while it holds Aborted (FC's and PB's pushes and replies, and its
  own) goes on air two more times, 200 ms apart, each in a later burst. A copy
  the station already acknowledged is dropped from RF's queue.
* **Readback queries.** 600 ms after the press the station asks FC, PB and RF
  together (BOARD_RECOVERY_REQUEST is Unordered), again 1 s after a reply that
  does not show the Abort and 2 s after an unanswered query, until each board
  is confirmed (`board_recovery/abort_confirm.rs`). Before, the AV bay was
  asked one board at a time behind the umbilical readback, with 2-3 s waits
  between asks, which put its confirmation at 4-15 s under 30-50 % loss.

## Measured (firmware simulator)

Abort on the pad (`tools/firmware_sim_e2e.py --abort-only`, the AV bay on the
radio only), every air packet lost at random both ways at the given rate
(`faults.radio_loss_pct`), a different loss pattern per run
(`FIRMWARE_SIM_RADIO_SEED`). "Acted": the last of FC, RF and PB latched (the
boards' native-SITL trace). "Confirmed": the last of the three confirmed at the
station. Seconds after the press.

| Loss | Runs | Acted p50 / p95 / max | Confirmed p50 / p95 / max | Query readback alone p50 / p95 |
| --- | --- | --- | --- | --- |
| 0 % | 20 | 0.17 / 0.24 / 0.24 | 0.31 / 0.38 / 0.38 | 2.06 / 2.88 |
| 10 % | 20 | 0.13 / 0.30 / 0.62 | 0.31 / 0.82 / 0.92 | 2.67 / 4.51 |
| 30 % | 20 | 0.28 / 0.75 / 0.78 | 0.66 / 1.57 / 1.69 | 4.74 / 8.41 |
| 50 % | 30 | 0.21 / 0.61 / 1.06 | 0.97 / 2.71 / 3.36 | 12.7 / 22.9 |
| 5 s cut, Abort 1 s in (link back 4.0 s after the press) | 20 | 4.33 / 4.46 / 4.54 | 4.46 / 4.59 / 4.68 | 5.35 / 5.55 |

The 50 % row is RF's final 600 ms re-push (1 of 30 runs over 3 s); with a 1 s
re-push it was 1.01 / 2.52 / 3.37 (20 other runs). Its maximum is a run where
17 RF air packets in a row were lost (1.1 s). Before these changes (same harness): at 30 % the AV bay
read back after 3.1-8.8 s and at 50 % after 6.1-15.1 s, although it had acted
after 0.07-0.37 s in all but one run (2.1 s, when the first ABORT copies were
lost).

The ground-test thrust runs (`--igt-source thrust`) confirm the Abort after
landing at 0 % in 0.42 s, at 30 % in 0.6-1.5 s and at 50 % in 1.4-4.3 s (four
runs). With the Abort pressed while the thrust stream runs, RF and FC latch
within 0.25-0.65 s, but PB, which takes the Abort only from the Aborted
FLIGHT_STATE that RF relays on CAN, latched 1.8-3.6 s after the press in four
runs (the AV bay confirmed in 2.6 s at 30 % and 3.9-4.3 s at 50 %): RF had the
FLIGHT_STATE but relayed it to PB and FC only with a later write. This is
still open; a CAN trace of RF's relay (`FIRMWARE_SIM_CAN_TRACE=1`) is the
next step.

## Diagnosis that led here (2026-12-09)

Before these changes the AV bay acted on the Abort within 0.07-0.4 s at 30 %
and 50 % loss in most runs; what failed the 3 s check was the confirmation:

* the station asked the AV bay one board at a time, first 1.5 s after the
  press (or after the umbilical readback), then waited 2 s after a reply that
  did not show the Abort (its first query often reached FC before the ABORT
  did) and 3 s after a lost one;
* the sticky ABORT copies took every station gap, so a readback query waited
  up to 3 s for a radio slot;
* the boards' Abort pushes were not tied to the press, so they could only
  show a board Aborted, never confirm it, and RF sent its own push once.

See `docs/firmware-sim.md` for the e2e runs.
