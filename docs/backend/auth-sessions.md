# Auth sessions: what the station stores

Every bearer credential the station issues lives in one table,
`auth_sessions`, in the authentication database (`./data/users.db`). The table holds
only a SHA-256 digest of each token, never the token. A raw token exists only
in the station's memory while a request is handled and in the one response
that issues it; it cannot be read back from the database, a list or a log.

## Row keys

The `token` column (primary key, so every lookup is an indexed equality
match) holds a typed digest:

| Credential | Token format | Stored row key |
|---|---|---|
| Account session (`POST /api/auth/login`) | URL-safe base64, 32 random bytes | `gsa1h:<sha256 hex>` |
| Paired (portable) session | `paired1.<payload>.<signature>` | `gsa1h:<sha256 hex>` |
| Watch token ([watch-direct.md](watch-direct.md)) | `gsw1.` + 32 random bytes | `gsw1h:<sha256 hex>` |
| Stream viewer token ([raw-stream-feed.md](raw-stream-feed.md)) | `gss1.` + 32 random bytes | `gss1h:<sha256 hex>` |
| Board data upload token ([external-board-sd-format.md](../integration/external-board-sd-format.md)) | `gsu1.` + 32 random bytes | `gsu1h:<sha256 hex>` |

The digest is taken over the token with surrounding whitespace trimmed.
Issue, lookup, sign-out, revoke and expiry all derive the row key the same
way (`auth::session_row_key`). A digest is not a credential: presenting one
as a Bearer token finds no row. The tokens are 256-bit random values (paired
sessions are signed), so an unsalted SHA-256 is enough; there is nothing to
guess.

Lists (`GET /api/admin/upload-tokens`, `GET /api/admin/stream-tokens`) show
the public id, label, issuer and times, never a token or its digest. Logs
show counts only.

The durable OBS Programme key follows the same rule in its own table
(`media_obs_key`, a digest only; see
[backend-contract.md](../backend-contract.md)).

## Expiry, sign-out and revocation

* A row past `expires_at_ms` is refused and removed; a background cleanup
  removes the rest.
* `POST /api/auth/logout` removes the row whose key is the presented token's
  digest. Signing out a phone session also removes the watch tokens it
  issued: each watch row's `session_type` carries the issuing session's
  fingerprint (the first 32 hex characters of the session token's SHA-256),
  never the token.
* Signing out a paired session writes a `revoked` tombstone under the
  token's digest until the token's own expiry, so a peer-issued portable
  session cannot come back.
* Upload and stream tokens are revoked by their public id
  (`session_type = upload|<id>` / `stream|<id>`); account changes remove
  rows by username.

## Upgrade from a station that stored raw tokens

Stations before this change stored account and paired session tokens raw.
At startup (`ensure_auth_sessions_table`) every row whose key is not one of
the digest forms above is rewritten in place to its digest, in one
transaction taken with `BEGIN IMMEDIATE` (a second process starting at the
same moment waits for the lock, up to SQLite's busy timeout of 5 s, instead
of failing on a lock upgrade). If a digest row for the same token
already exists (a downgrade and upgrade again), one row is kept, and it is
`revoked` if either row was, so a session signed out on the older build stays
signed out. The digest is exactly what the holder's token now looks up, so
nobody is signed out and paired-session tombstones stay in force. Digest rows
are never touched, so the migration runs on every start and changes nothing
after the first one. Only the number of rewritten rows is logged.

Hashing in place was chosen over invalidating the rows: invalidation would
sign out every phone, watch and console on the next restart, possibly right
before a test, and deleting tombstones would revive revoked paired sessions.
Neither is a lockout risk for administrators: accounts and passwords live in
`users.json`, not in `users.db`, so signing in again always works, and a lost
administrator is restored locally with `backend/tools/users_config_gui.py`
([application-administration.md](../application-administration.md)).
