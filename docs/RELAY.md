# Relay protocol v0

A sandboxed page can't open sockets, but it can `fetch()`. The relay turns
HTTP requests into TCP streams. Reference server: `crates/relay`. Reference
client: `web/relay-client.js`. In production the server is a service you point
the page at; the dev instance is just `cargo run -p subimago-relay`.

## Endpoints

| | |
|---|---|
| `POST /v1/session` | Create a session. Returns `{"id","max_payload","max_wait_ms","idle_timeout_s"}`. |
| `POST /v1/session/{id}/exchange?wait=MS` | Body: client frames. Response: server frames, plus `X-Seq`. Holds the response up to `wait` ms (max 30000) until data is available. |
| `DELETE /v1/session/{id}` | Drop the session and all its streams. |
| `GET /v1/health` | Liveness. |

If the server has a token, send `Authorization: Bearer <token>`. CORS is open
(`*`) and `X-Seq` is exposed; a hosted deployment should pin origins.

## Frames

`kind:u8 | stream:u32 BE | len:u32 BE | payload` (payload <= 64 KiB). Stream ids
are chosen by the client.

| kind | client -> server | server -> client |
|---|---|---|
| 1 OPEN | payload `host:port` (IPv6 as `[::1]:80`) | connected |
| 2 DATA | bytes to send | bytes received |
| 3 CLOSE | half-close (done writing) | remote finished; stream is gone |
| 4 ERROR | | failed (message); stream is gone |
| 5 RESET | abort now | |

## Ordering rules

- The client must send exchanges that carry frames **one at a time**, so frames
  reach the server in order. The reference client does this.
- A long-poll (`wait`>0) may be in flight concurrently with sends. Responses can
  therefore finish out of order; every response carries `X-Seq` (0, 1, 2, ...,
  every response counts, empty ones too) and the client must process them in
  that order.

## Policy and security

- Default: public internet only. Loopback, RFC1918, link-local (cloud metadata),
  CGNAT, ULA, multicast and v4-mapped/NAT64 equivalents are refused. The check
  runs on the **resolved** address that is then connected to, so DNS rebinding
  can't slip past it.
- Optional destination port allowlist, per-session stream cap, session cap,
  idle expiry.
- The relay sees plaintext TCP. TLS is the guest's job, so for HTTPS it only
  sees ciphertext. The relay is still a trusted component for availability and
  metadata (who talks to whom).
- `--allow-private` is for development only. Don't expose a relay that has it.

## Known limits (v0)

- TCP only. UDP and DNS-as-a-service (guest `getaddrinfo` currently has to be
  answered by the in-WASM gateway, which needs a `RESOLVE` frame) come next.
- Every guest->remote write costs an HTTP round trip to the relay (no streaming
  request bodies; they need HTTP/2 and a Chromium-only `duplex: 'half'`).
  Writes issued while a send is in flight are coalesced into the next request.
- Server->client uses long-poll, not a streaming response, so it works through
  buffering proxies. A streaming `GET` is a possible optimization.
- Sessions are in memory on one node; no resume after relay restart.
