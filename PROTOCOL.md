# FSC protocol v1

FSC is an application protocol with interchangeable transports. Authentication, command IDs, cancellation, output framing and download receipts have the same semantics in all transports. Uploads use [tus 1.0](https://tus.io/protocols/resumable-upload) over HTTP(S).

## Links and transports

`fsc://authority/runner_name/64_hex_token[?transport=tcp|tls|udp|wss]`

Omitting the transport selects WSS. The public authority is independent of the listener address and port when `--domain` is supplied. Names contain 1–64 ASCII letters, digits, underscores or hyphens. Tokens contain 32 random bytes, hex encoded. Tokens authorize reconnects until the runner stops; they are not one-time pairing codes. Restart rotates the token. No token is sent in an HTTP path or query.

| Transport | Command endpoint | Authentication | tus endpoint |
|---|---|---|---|
| wss | `wss://authority/v1/name` | HTTP `Authorization: Bearer token` | `https://authority/tus/name` |
| tls | FSC frames over TLS/TCP | First application frame | `https://authority/tus/name` |
| tcp | FSC frames over plaintext TCP | First application frame | `http://authority/tus/name` |
| udp | FSC frames on one QUIC bidirectional stream | First application frame | `https://authority/tus/name` on TCP |

TLS/QUIC use trusted certificates and hostname/IP verification; `--ca-cert` supports private CAs. QUIC ALPN is `fsc/1`. It uses Quinn's reliable transport and does not implement a separate datagram reliability algorithm. QUIC 0-RTT command execution is not enabled. The current version multiplexes all requests on one QUIC stream; it does not assign a separate QUIC stream per command. There is no automatic transport downgrade.

TCP requires explicit `--allow-insecure` at both server and client for non-loopback hosts. The development query `?transport=ws` is accepted only with a literal loopback IP. HTTP reverse proxies must forward WebSocket upgrades and tus requests. HTTP/3 is not implemented.

## Record layer

WSS uses WebSocket text messages for JSON and binary messages for byte streams. Other transports send the four-byte preface `FSC1`, then records:

```text
u32 big-endian payload length | u8 record kind | record data
```

Record kinds: `0` UTF-8 JSON, `1` binary application data, `2` ping, `3` pong, `4` close with empty data. Payload length includes the kind byte. Maximum record payload is 262154 bytes. Ping and pong data is at most 125 bytes. The first record must be JSON authentication:

```json
{"version":1,"runner":"deploy","token":"64_hex_characters"}
```

Authentication has a five-second timeout and a 1024-byte JSON limit. Command control messages have a 65536-byte limit. A peer first receives:

```json
{"event":"hello","version":1,"ttl_remaining_secs":null,"max_chunk":262144}
```

`ttl_remaining_secs` is null for unlimited lifetime. An explicit TTL applies across all connections from listener readiness. Stopping or expiration closes the listener and cancels active command process groups. Routine cleanup may take several seconds.

## Command messages

```json
{"op":"exec","id":1,"command":"pwd","cwd":null,"timeout_secs":300}
{"op":"cancel","id":1}
{"op":"download","id":2,"path":"build.tar"}
```

IDs are unsigned 64-bit integers scoped to a connection. Use a fresh increasing ID for each new request; active IDs must be unique. Cancel targets an active command or download. Commands use `/bin/sh -c` on Unix and Windows PowerShell with a UTF-16 encoded command on Windows, with closed stdin and piped stdout/stderr. Unix commands have their own process group. Windows commands start suspended, are assigned to a kill-on-close Job Object, and are resumed only after assignment. Default command timeout is 300 seconds; supported range is 1–86400. `cwd` defaults to the runner root; commands retain the runner user's filesystem privileges.

```json
{"event":"started","id":1}
{"event":"exit","id":1,"code":0,"reason":"completed"}
{"event":"error","id":1,"message":"runner command capacity reached"}
```

Exit reasons include `completed`, `failed`, `cancelled`, and `timeout`. Signaled/cancelled processes may have null exit codes. Output for one command precedes its exit event. Requests and output from different commands may interleave. Commands are never replayed automatically after disconnect.

Application binary data:

```text
u8 stream kind | u64 big-endian request ID | bytes, at most 262144
```

Kinds are `2` stdout, `3` stderr, `4` download. JSON and binary framing provide boundaries independent of network packet boundaries. No binary upload kind exists: use tus.

The CLI emits NDJSON, converting command bytes to `{"event":"output","id":1,"stream":"stdout","encoding":"utf8","data":"..."}`. Non-UTF-8 chunks use `encoding: "base64"`; decoding is per chunk and preserves exact bytes. The CLI's stdin mode accepts exec/cancel messages. File transfers are exposed through their CLI flags.

## Downloads

`download_ready` supplies `id` and `size`. Binary kind 4 carries bytes. `downloaded` includes `id`, `size`, and a hex `sha256` receipt. The CLI writes to a private temporary file and publishes it without overwriting an existing destination only after verification. Downloads are not resumable in v1. A concurrently modified source is not a filesystem snapshot.

## tus uploads

All requests require `Authorization: Bearer token`. OPTIONS returns supported versions, extensions and configured maximum upload size. Every non-OPTIONS request requires `Tus-Resumable: 1.0.0`. Version mismatch returns 412 and `Tus-Version`.

POST to `/tus/name` creates a known-length upload with an empty body and `Upload-Length`. Destination comes from base64 metadata `path`, falling back to `filename`. Metadata `sha256`, when present, is a base64-encoded hexadecimal whole-file SHA-256 digest. Unsupported deferred-length, creation-with-upload, concatenation and checksum-extension requests are rejected. The server advertises only `creation` plus `expiration` when a runner TTL exists.

A 201 response supplies a relative Location. HEAD on that resource returns `Upload-Offset`, `Upload-Length`, original metadata, and `Cache-Control: no-store`. Expiring runners include `Upload-Expires` on creation, HEAD and PATCH responses. PATCH requires `Content-Type: application/offset+octet-stream` and matching `Upload-Offset`; an offset conflict returns 409 without applying the body. `X-HTTP-Method-Override` is supported. Successful PATCH returns 204 with the new offset. Resources being written may return 409 to concurrent requests.

Received bytes survive an interrupted PATCH. The on-disk temporary file length is authoritative when resuming, including a dropped request future during an asynchronous write. After the final PATCH, a background task verifies optional whole-file metadata, flushes, syncs and publishes without overwriting. This task survives a network disconnect; HEAD may return 409 while finalization holds the resource lock. The FSC client polls HEAD until its receipt includes `X-FSC-SHA256`; upload success is reported only then. A mismatched whole-file digest discards the resource, and subsequent HEAD returns 404; this is not the tus per-PATCH checksum extension. Empty files complete at creation.

The FSC client uses 4 MiB PATCH requests, checks server offsets, stores a private local resume record with URL/file identity, retries transient failures and queries HEAD before resuming. No connection token is stored in resume records. URLs must stay at the same origin and runner prefix; redirects are disabled. Repeating the command after a client restart reuses the saved resource if the source hash and destination match.

Resource metadata is in memory for the runner's lifetime. Network interruption is resumable; runner restart/stop/expiry is not. At most 128 resources are retained; completed receipts can be evicted to admit new uploads. Paused uploads do not occupy active-transfer permits. Incomplete temporary files are removed during normal runner cleanup; forced process termination can leave orphan temporary files.

## Limits and operations

Default global limits are 16 command jobs, 4 active transfers and 16 connections. Output queues contain at most 32 messages per connection. Stream chunks are at most 256 KiB; the server does not read whole uploads into memory. Per-file upload limit defaults to 64 GiB. Busy requests fail explicitly rather than creating an unbounded queue. These are resource bounds, not bandwidth guarantees or filesystem quotas.

FSC's shell access is the runner user's access. The working directory and transfer-path checks are not a command sandbox. On Unix, an intentionally detached descendant may escape process-group cleanup; use OS isolation for stronger confinement. The TLS provider is Rustls with ring; this build does not provide post-quantum key exchange.

Named runner settings live in a private local registry. An exclusive file lock identifies a running instance. Stop requests use an ephemeral loopback TCP listener and a random per-instance control nonce, rather than signaling a PID read from disk. Registry file locking uses the platform file-lock API. Unix state directories require owner-only permissions; Windows defaults to the current user's LocalAppData directory and inherits its ACLs. `list` omits credentials; `start` rotates the connection token. Missing TTL means an unlimited process lifetime, not automatic startup after reboot.
