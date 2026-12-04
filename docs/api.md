# Classets sync API v1

The contract between the web app (`wdonayre/classets-web`) and the desktop and mobile apps
(`wdonayre/classets`). Both repos keep a copy of this file; change both together.

Base URL: `{server}/api/v1`. JSON in and out (`Content-Type: application/json`).
Times are ISO-8601 UTC strings. Sizes are bytes. Hashes are lowercase hex SHA-256.

## Authentication

### Pairing (no auth)

A device creates an ed25519 key pair, keeps the secret key on the device, and starts pairing:

`POST /pair/start`
```json
{ "name": "WILLIAM-PC", "os": "windows|macos|linux|ios|android", "app_version": "0.1.0",
  "public_key": "<base64, 32 bytes>", "kind": "desktop|mobile" }
```
`201`
```json
{ "pairing_id": "<uuid>", "user_code": "KQ7M-4TZP", "verification_url": "https://…/approve?code=KQ7M-4TZP",
  "expires_in": 600, "interval": 3 }
```

The person opens `verification_url` in a browser, signs in, and an owner or admin approves.
Meanwhile the device polls every `interval` seconds:

`POST /pair/poll` `{ "pairing_id": "<uuid>" }`

- `202` `{ "status": "pending" }`
- `200` `{ "status": "approved", "device_id": "<uuid>", "token": "<secret, shown once>",
  "user": {"id": 1, "name": "William", "email": "…"}, "workspace": {"id": 1, "name": "…"} }`
- `410` `{ "status": "expired" | "denied" | "claimed" }` (a token is handed out once only)

### Signed requests (every other endpoint)

Headers on every request:

| Header | Value |
|---|---|
| `Authorization` | `Bearer <token>` |
| `X-Classets-Device` | `<device_id>` |
| `X-Classets-Timestamp` | Unix seconds |
| `X-Classets-Signature` | base64 ed25519 signature of the string below |

String to sign (four lines joined with `\n`, no trailing newline):
```
{METHOD}
{PATH including /api/v1 and the query string, exactly as sent}
{TIMESTAMP}
{sha256 hex of the raw request body; of the empty string for GET}
```
The server refuses (`401`) a bad token, a revoked or pending device, a bad signature, or a
timestamp more than 300 s away from server time. A revoked device gets
`401 {"error":"revoked","wipe":true|false}`; with `wipe: true` it deletes its synced files.

## Endpoints

### `GET /me`
`{ "device": {"id","name","status","kind"}, "user": {...}, "workspace": {"id","name","kind": "personal|organization"}, "role": "owner|admin|member" }`

### `GET /folders`
Top-level and nested folders this device may sync, with the effective rules:
```json
{ "folders": [ { "id": 3, "path": "Clients/Alab Apparel", "access": "edit|view",
                 "travel": "cloud_direct|direct_only", "mode": "sync|on_demand|off" } ] }
```
Folders whose travel rule is `web_only` or `hidden`, or the person has no access to, are not listed.

### `GET /changes?since={cursor}&limit={n}`
Changes to files inside folders this device syncs (`mode` = `sync`), oldest first.
`cursor` starts at `0`. `limit` ≤ 1000 (default 500).
```json
{ "changes": [ { "id": 41, "path": "Clients/Alab Apparel/cover.jpg", "deleted": false,
                 "version_id": 88, "sha256": "…", "size": 4404019,
                 "modified_at": "2026-11-25T01:14:00Z", "stored": true } ],
  "cursor": 41, "has_more": false }
```
`stored: false` means the server has no copy of that version (a `direct_only` folder): fetch it from
another device.
A `deleted: true` change has the last `version_id` and no `sha256`/`size`.

### `POST /files/intent`
The device wants to upload a new or changed file.
```json
{ "path": "Clients/Alab Apparel/cover.jpg", "sha256": "…", "size": 4404019,
  "modified_at": "2026-11-25T01:14:00Z", "base_version_id": 87 }
```
`base_version_id` is the version the device last saw at that path (`null` for a new file).

Missing subfolders are made on the way. A path under a top-level folder that doesn't exist yet
(a folder made on the computer, or a linked folder) makes that folder too when the person is an
owner or admin; others get `403 forbidden`. A file with no folder (`"loose.png"`) gets
`422 {"error":"bad_path"}`: the desktop app shows it as not synced.

- `200 {"action":"done","version_id":89}` — the server already had these bytes; nothing to upload
  (it copies them inside the bucket).
- `200 {"action":"upload","upload_id":"<uuid>","url":"…","method":"PUT","headers":{…},"expires_in":600}`
  — send the raw bytes with exactly that method and headers, then commit.
- `409 {"error":"conflict","current_version_id":90}` — someone changed the file since
  `base_version_id`. Keep both: rename the local file to
  `{name} (conflict {DEVICE} {YYYY-MM-DD}){.ext}` and upload it as a new file.
- `403 {"error":"forbidden"}` — no edit access to that folder.
- `200 {"action":"done","version_id":92,"stored":false}` — the folder's travel rule is
  `direct_only`: the server recorded the version (hash + size) and never wants the bytes. They stay
  on this device and reach other devices directly (see Direct sync below). Phones get
  `403 {"error":"direct_only"}` instead.
- `403 {"error":"quota_full","used":…,"limit":…}` — the workspace is on built-in storage and this
  file would pass its limit. Keep the file queued and try again later (the owner can free space or
  switch to their own R2). Not 409, so it is never mistaken for a conflict.
- `403 {"error":"storage_not_set"}` — the workspace has no cloud storage yet and this
  server does not keep files itself (`CLASSETS_LOCAL_STORAGE=false`); retry after the owner
  connects R2.
- `422` — bad path (must sit inside a listed folder; no `..`, no leading `/`).

### `POST /files/commit` `{ "upload_id": "<uuid>" }`
`200 {"version_id": 91, "path": "…"}`. The server checks the stored object's size and
hash first; `422 {"error":"mismatch"}` if they differ (upload again).

### `GET /files/versions/{version_id}/download`
`200 {"url":"…","expires_in":600}` — a one-file link (GET the bytes from it).
`409 {"error":"not_stored"}` — that version lives on devices only; fetch it directly.

### `POST /files/delete` `{ "path": "…", "version_id": 91 }`
Moves the file to Trash. `409` if `version_id` is no longer current.

### `POST /heartbeat` `{ "pending_up": 0, "pending_down": 3, "local_bytes": 123 }`
`200 {"ok": true}`. Updates "last seen" and status on the Devices page.

### Mobile companion

`GET /browse?path={folder path, empty for root}` — folders and files the person can see,
regardless of device sync rules (`hidden` excluded):
```json
{ "path": "Clients", "folders": [ {"name":"Alab Apparel","path":"Clients/Alab Apparel"} ],
  "files": [ {"name":"cover.jpg","path":"…","size":1,"version_id":88,
              "modified_at":"…","thumb_url":"…|null"} ],
  "can_upload": true }
```
`thumb_url` is a signed link valid for one hour. Folders with travel `direct_only` refuse
uploads from phones with `403 {"error":"direct_only"}`.
Uploads from the phone use `/files/intent` + `/files/commit` with `base_version_id: null`.

`GET /pairings/pending` (owner/admin) → `{ "pairings": [ {"user_code","name","os","kind","requested_by","created_at"} ] }`
`GET /pairings/{user_code}` (owner/admin) → the same fields for one code, so a phone can show
which device it is before approving. Works for a member's request in this workspace or a fresh
code shown on a device in front of the owner/admin; anything else is `404 not_found`.
`POST /pairings/{user_code}/approve` → `{ "device_id": "…" }` (a fresh code becomes the approver's
own device; a member's request stays theirs) · `POST /pairings/{user_code}/deny`.

## Direct sync

Design: `docs/direct-sync.md` in the desktop repo. Desktop devices only (phones get `403`).

### `POST /direct/hello` `{ "port": 47811, "addresses": ["192.168.1.20"] }`
Sent with every heartbeat while the device listens for peers. `addresses` are its local IPs (max 8).
`200 {"ok": true, "server_key": "<base64 ed25519 public key>"}`.

### `POST /direct/ticket` `{ "version_id": 92 }`
Permission to fetch one version from another device. Same access rules as a cloud download, and
the folder must sync to this device.
```json
{ "ticket": "<base64 of the JSON below>", "sig": "<base64 ed25519 signature of those bytes>",
  "server_key": "<base64>",
  "peers": [ { "device_id": "…", "name": "STUDIO-PC", "public_key": "<base64>", "port": 47811,
               "addresses": ["192.168.1.20", "203.0.113.7"] } ] }
```
Ticket JSON: `{"v":1, "from":"<requester device id>", "from_key":"<requester public key>",
"version_id":92, "sha256":"…", "size":9, "serve":["<device ids allowed to serve>"], "exp":<unix>}`
(valid 10 minutes). Peers are active desktops whose person can see the folder, whose rules sync it,
and that said hello in the last 2 minutes.

### Device to device (QUIC, ALPN `classets-direct/1`)
TLS 1.3 both ways; each side's certificate carries its device key and must match the public key
the server listed (pinned, no certificate authority). On one bidirectional stream the requester sends
one JSON line `{"ticket":"…","sig":"…"}`. The serving device checks the server signature, `exp`,
that its own id is in `serve` and that the TLS client key equals `from_key`, then answers one JSON line
`{"ok":true,"size":9}` followed by exactly `size` bytes, or `{"ok":false,"error":"not_found|denied"}`.
The requester checks size and sha256 before using the file.

### `POST /direct/done` `{ "version_id": 92, "from_device_id": "…", "bytes": 9 }`
Logs the move in the activity log. `200 {"ok": true}`.
