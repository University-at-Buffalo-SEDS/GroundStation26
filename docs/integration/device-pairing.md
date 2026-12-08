# Pair extra hardware

Extra hardware (today the HTFP test-fire data board and its desktop UI,
analog_tears) gets its station credential by **pairing**: the station shows a
one-time code, the device's operator types it on the device, and the device
receives its own token. Nobody copies a token by hand.

The routine is generic. The station keeps a registry of hardware kinds (one
entry now, `HTFP`); each kind names its label, the permissions its credential
holds and the instructions shown beside the code. The UI lists whatever the
station serves.

Extra hardware is **data ingress only**. A paired HTFP streams and uploads
board data; it never sequences, opens or closes the launch clock or decides
anything (a Valve Board sequences).

Source: `backend/src/device_pairing.rs`; the token is a board data upload token
(`backend/src/auth/upload_tokens.rs`, [external-board-sd-format.md](external-board-sd-format.md)
section 5.1).

## 1. In the GroundStation app

Settings › Ground Station › Pairing (administrators), below Station pairing:
**Pair extra hardware**.

1. Pick the kind (with one kind it is preselected) and, if wanted, a label for
   this pairing (for example "Test stand laptop") and how long the device's
   token stays valid (default 365 days).
2. **Show pairing code**. The station shows a code such as `7Q4M-K2XD`, a
   five-minute countdown and the kind's instructions ("Enter this code in the
   HTFP UI: Pair with station.").
3. On the device, enter the station's address and the code. The panel follows
   the code: waiting → **Paired: <device name>**. **Cancel** withdraws a code
   that is still waiting.

Below, **Paired devices** lists the tokens pairing issued (label
`"<kind>: <device name>"`, issuer, expiry marks) with **Revoke**. They are
ordinary upload tokens and also appear in the full token list. **Advanced:
issue an upload token by hand** keeps the manual route (Data Export ›
Recordings › Upload board SD files offers the same).

Pairing the same device (same `device_id`) again revokes its earlier token, so
a device holds one token at a time.

## 2. The code

* 8 symbols of Crockford base32 (`0-9 A-Z` without `I L O U`), 40 bits from the
  system CSPRNG, shown as `XXXX-XXXX`.
* Typing is forgiving: case is ignored, dashes and spaces are dropped, `O` reads
  as `0` and `I`/`L` as `1`.
* Single use; valid **5 minutes**; at most **4** codes wait at once (a fifth
  answers 409 `too_many_codes`).
* The station keeps only an HMAC-SHA-256 of each code under a per-process
  random key and compares in constant time. Codes live in memory: a restart
  forgets them.
* Codes and tokens never appear in URLs or the log.

## 3. API

Errors are JSON `{"status":"error","code":"…","message":"…"}`.

### `GET /api/pairing/device-kinds` (administrator)

```json
[{"kind":"HTFP","label":"HTFP test-fire data board","permissions":["upload_board_data"],
  "description":"…","instructions":"Enter this code in the HTFP UI: Pair with station."}]
```

### `POST /api/pairing/device-codes` (administrator)

Request `{"kind":"HTFP","label":"Test stand laptop","ttl_hours":8760}`;
`label` (≤ 64 characters) and `ttl_hours` (the device token's lifetime,
1–8760, default 8760 = 365 d) are optional.

```json
{"id":"0123456789abcdef","code":"7Q4M-K2XD","kind":"HTFP","label":"Test stand laptop",
 "expires_at_ms":1767225900000,"expires_in_ms":300000,"ttl_hours":8760,
 "instructions":"Enter this code in the HTFP UI: Pair with station."}
```

`expires_in_ms` is from the station's clock; count down from it on a device
whose clock may differ. The answer carries `Cache-Control: no-store`. 400
`unknown_kind` / `invalid_request`, 409 `too_many_codes`.

### `GET /api/pairing/device-codes/{id}` (administrator)

```json
{"id":"0123456789abcdef","kind":"HTFP","label":"Test stand laptop","state":"claimed",
 "expires_at_ms":1767225900000,"expires_in_ms":0,"device_name":"HTFP test stand",
 "claimed_at_ms":1767225700000,"token_id":"fedcba9876543210","reason":null}
```

`state` is `waiting`, `claimed`, `expired` or `cancelled` (`reason` says why:
an administrator, too many wrong codes, or the token could not be issued). A
finished code is reported for 15 minutes, then 404 `not_found`.

### `DELETE /api/pairing/device-codes/{id}` (administrator)

Cancels a waiting code and answers its status. `POST
/api/pairing/device-codes/{id}/cancel` is the same (for clients without
DELETE). A code no longer waiting is left as it is.

### `POST /api/pairing/claim` (no sign-in)

The device's call, over plain HTTP (`http://<station>:3000`) or HTTPS. No
`Authorization` header is needed.

```json
{"code":"7Q4M-K2XD","kind":"HTFP","device_name":"HTFP test stand","device_id":"htfp-ui-6c1e0b"}
```

* `device_name`: 1–64 characters, no control characters; shown to operators.
* `device_id`: 1–128 printable ASCII characters without spaces, stable for the
  device (the HTFP UI keeps a random id in its settings). Re-pairing with the
  same id revokes the earlier token.

200:

```json
{"token":"gsu1.…","token_id":"fedcba9876543210","kind":"HTFP","expires_at_ms":1798761700000,
 "station_id":"primary","station_name":"Ground Station",
 "tls_cert_sha256":"3f…a1","http_port":3000,"https_port":443}
```

* `token`: a board data upload token, shown once (`Cache-Control: no-store`).
  Send it as `Authorization: Bearer <token>`. It reaches exactly what a token
  an administrator issues by hand reaches
  ([external-board-sd-format.md](external-board-sd-format.md) section 5.1):
  the SD upload endpoints, `POST|GET /api/ingest/live/HTFP`,
  `GET|POST /api/ingest/live/HTFP/calibration` and its own logout. While a paired
  HTFP token is valid, the Calibration tab lists the HTFP calibration
  channels (htfp-live-ingest.md section 2.6); revoked or expired, they are
  hidden (the stored calibration is kept). Its issuer is the administrator who showed the code; it stays valid
  while that account is an enabled administrator, until it expires or is
  revoked.
* `station_id`: the paired installation's station id, else `primary` / `rrls`.
  `station_name`: `GS_STATION_NAME`, else "Ground Station" / "RRLS".
* `tls_cert_sha256`: SHA-256 (lower-case hex) of the station's HTTPS leaf
  certificate (DER), null when HTTPS is off. A device that wants HTTPS pins
  this instead of trusting the self-signed certificate blindly. The certificate
  is regenerated when the station's names change or it nears expiry; pair again
  then.
* `http_port`, `https_port` (null when HTTPS is off): where the station listens.

Refusals:

| Status | `code` | When |
| --- | --- | --- |
| 403 | `pairing_code_invalid` | wrong, expired, used or cancelled code, or a code for another kind: one answer for all |
| 429 | `rate_limited` | over the limits below; `retry_after_ms` (and `Retry-After`, seconds) |
| 400 | `invalid_request`, `unknown_kind` | malformed body, bad `device_name`/`device_id`, a kind the station does not pair |
| 500 | `pairing_failed` | the station could not store the token; show a new code |

A code whose administrator is no longer an enabled administrator gives no
token (403 `pairing_code_invalid`; the code is cancelled).

### Limits and the brute-force guard

* **5 claims per minute per client address** (the TCP peer; forwarding headers
  are not trusted) and **30 per minute from all clients**: every claim counts,
  right or wrong.
* **5 wrong codes while any code is live invalidate every live code**
  (`reason`: too many wrong codes). The administrator shows a new code.
* With 40-bit codes, at most 4 live and 30 guesses a minute, guessing a code
  in its five minutes is out of reach; the invalidation stops it after five.

## 4. Audit

The station log records, with the code's public `id` and never the code or a
token: a code created (by whom, kind, label, token lifetime), claimed (device
kind, name and id, client address, the upload token's id, the issuer, earlier
tokens revoked), each invalid attempt (client address, count), the
invalidation, a cancel (by whom) and a failed issue.

## 5. Adding a kind

Add an entry to `KINDS` in `backend/src/device_pairing.rs`: `kind`, `label`,
`permissions`, `description`, `instructions`. A kind that needs a credential
other than a board data upload token (other permissions, another router
scope) adds that issue path in `claim`. The UI needs no change.
