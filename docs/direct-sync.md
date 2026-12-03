# Direct sync (device to device)

Files move straight between a person's devices instead of through the bucket. The server still
keeps the file list, versions and access rules; only the bytes take a different road.

## What changes per folder travel rule

| Travel rule | Upload | Download |
|---|---|---|
| `cloud_direct` | to the bucket, as before | from a device on the same network when one has the file, else from the bucket |
| `direct_only` | **never** to the bucket: the server records the version (hash, size) with no stored copy | only from another device that has it; waits while none is online |

## Pieces

1. **Server key.** The web app has an ed25519 key derived from `APP_KEY`. Devices learn its
   public key from `/direct/hello` and `/direct/ticket` (over the same TLS they already trust).
2. **Hello.** While running, each desktop tells the server its direct port and local
   addresses (`POST /direct/hello`, every 30 s with the heartbeat). The server also notes the
   public address it sees.
3. **Ticket.** Before fetching a version from a peer, a device asks the server
   (`POST /direct/ticket {version_id}`). The server checks the same access rules as a cloud
   download and returns:
   - a ticket signed by the server key: requester device id + public key, version, sha256,
     size, the device ids allowed to serve it (same workspace, active, their person can see
     the folder), expiry (10 min);
   - those peers with their public keys and addresses (seen in the last 2 minutes).
4. **Find.** Devices also announce themselves on the local network with mDNS
   (`_classets._udp.local.`, TXT `d=<device id>`), so a peer is found even if its hello is stale.
5. **Connect.** QUIC (quinn) with TLS 1.3. Each side's certificate is made from its device key
   and is checked against the public key the server listed (pinned, no certificate
   authority), so the connection is end-to-end encrypted between the two devices.
6. **Ask.** On a stream the requester sends `{ticket, sig}`; the serving device checks the server
   signature, the expiry, that it is in the allowed list, and that the TLS client key is the
   requester key in the ticket. It looks the hash up in its own index, re-checks the file on disk
   and sends `{ok, size}` then the bytes. The requester checks size + sha256 before using them.
7. **Log.** The requester reports `POST /direct/done {version_id, from_device_id, bytes}`; the
   server records it in the activity log and the bandwidth counters ("moved directly").

## Not in this step

- Across the internet without a shared network: hole punching and a relay (next step). Until
  then a `direct_only` file reaches a device only when a device holding it is on the same
  network (or reachable at the addresses it reported).
- Previews for `direct_only` files (the server never has the bytes; later the device can upload
  a thumbnail only).
- Downloading `direct_only` files in the browser: the web shows "Only on your devices".
