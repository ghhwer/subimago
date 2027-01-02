# The relay's protocol

A page cannot open sockets, but it can `fetch()`. The relay turns its HTTP requests into TCP connections and datagrams. It is the part of `subimago-server` that
gives machines a network, under `/relay`: `POST /relay/v1/session`, and so on. This page is for whoever writes another client or relay. An app only says
`network: true` ([the SDK](SDK.md#boot-a-release)), and [Run a server](SERVER.md#who-may-use-the-network) says who may use it.

## Endpoints

| | |
|---|---|
| `POST /v1/session` | Create a session. Returns `{"id","max_payload","max_wait_ms","idle_timeout_s"}`. |
| `POST /v1/session/{id}/exchange?wait=MS` | Body: client frames. Response: server frames, plus `X-Seq`. Holds the response up to `wait` ms (max 30000) until data is available. |
| `DELETE /v1/session/{id}` | Drop the session and all its streams. |
| `GET /v1/health` | Liveness. |

If the server has a token, send `Authorization: Bearer <token>`. Every site may read the replies, also a refusal, and `X-Seq` is exposed.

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
| 6 RESOLVE | payload: a host name (the id is from the same space as streams) | its addresses, textual, one per line. Otherwise `ERROR` |
| 7 WINDOW | payload `u32 BE`: how many more DATA bytes the server may send on this stream | |
| 8 PING | payload: an IPv4 address | empty: it answered. Otherwise `ERROR` |
| 9 UDP | payload `ip:port`: open a datagram flow | |

## UDP and ping

A server can turn both off. The address and port policy applies.

A UDP flow is a stream opened with `UDP`: each `DATA` frame is one datagram, there is no
window, and datagrams are dropped, not queued, when a side falls behind. The relay closes a
flow after 60 seconds of silence. Since it all travels over HTTP, datagrams arrive late
rather than lost, so protocols that measure timing suffer.

For ping the relay runs its machine's `ping` once per request, so it needs no privileges of
its own; a session has at most 8 in flight. The time the guest sees is the relay's ping plus
the trip to the relay. There is no traceroute: the gateway ignores pings with a TTL under
32, and does not report ICMP errors for UDP.

## Flow control

The server sends at most 512 KiB of DATA on a stream before it needs a `WINDOW`, so a
slow reader slows its own remote instead of filling the page's memory. The reference
client grants automatically after `onData` returns, unless `stream.autoGrant` is false.
In the other direction the relay has no window: the client knows the server took the
bytes when the exchange carrying them returns. So a client that sends frames has to keep a long-poll going while it waits for that.

## Limits of a session

What one session can make the relay hold is bounded. The reference client does not run into the
limits on exchanges, streams and lookups by itself, and the two on what is queued only slow it down:

| | |
|---|---|
| exchanges at a time | 4. One more is refused with `429`, before its body is read; the reference client ends the session with `relay error 429` on every stream. It has at most two: one that sends, one long-poll. |
| body of an exchange | 4 MiB, else `413`. All of it has to arrive within 120 s (for 4 MiB, at about 280 kbit/s), else `408`, and none of its frames count. The `wait` for server frames begins only after that. |
| DATA on its way to targets | 16 MiB over all streams. Beyond that, the exchange carrying more returns only when targets have read some; datagrams are dropped. |
| frames waiting for the client | about 1 MiB of DATA, 2 MiB with the other kinds. Beyond that, remotes are not read, and an exchange whose frames need an answer returns only when a long-poll has taken some. |
| streams and UDP flows | 256. A closed one counts until its `CLOSE` or `ERROR` is queued. |
| lookups, pings | 64 and 8, each until its answer is queued |

## The gateway speaks it too

The in-wasm gateway has no sockets. It emits these frames to its host and takes them
back (`sdk/net.js` maps them onto the relay client; `crates/cli/src/net.rs` onto native
sockets). There `WINDOW` also flows towards the gateway, as the host's acknowledgement
of bytes written.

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
- The server's options can allow only some ports, and private addresses.
- A session that is silent for two minutes ends (`--idle-secs`).
- The relay sees plaintext TCP. TLS is the guest's job, so for HTTPS it only
  sees ciphertext. It always sees who talks to whom.

## Known limits

- No ICMP other than ping. Datagrams over 1472 bytes are dropped (no fragmentation).
- A remote that finishes sending closes the whole stream: half-close works only from
  the client's side.
- A remote that reads slowly delays every client->server exchange of its session.
- With several MiB in flight in both directions a session can stall: window grants wait behind the
  data being sent, which the remote does not read until its own output is taken.
- The reference client puts everything that piled up into one request, so more than 4 MiB written
  at once ends the session with `413`.
- Every guest->remote write costs an HTTP round trip to the relay (no streaming
  request bodies; they need HTTP/2 and a Chromium-only `duplex: 'half'`).
  Writes issued while a send is in flight are coalesced into the next request.
- Server->client uses long-poll, not a streaming response, so it works through
  buffering proxies.
- Sessions are in memory on one node; no resume after relay restart.
