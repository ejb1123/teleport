# Prometheus metrics

The host, the client and the relay can serve their live numbers to
Prometheus (or anything that reads its text format) at
`http://127.0.0.1:PORT/metrics`. It is **off unless you turn it on**, and
**only this computer can read it**: the page listens on a loopback address
and nothing else.

Status: development (2026-12). Covered by unit tests in
`src/prometheus.rs` (the format, the loopback rules, a real scrape over a
socket on 127.0.0.1), `src/daemon.rs` and `src/launcher/view/host_parts.rs`.

For one session's numbers to keep or attach to a bug report, see
[recording metrics](performance.md#recording-metrics) instead.

## Turning it on

### Host, from the app (no Terminal)

- **macOS:** Teleport → **Settings → This Mac → Options**.
- **Linux** (with the Teleport system service): **Settings → This computer
  → Configuration**.

Tick **Prometheus metrics (this computer only)**. The host restarts with
the setting (connected sessions end) and the row shows the page's address
with a **Copy** button. If another program already uses the port, the row
says so and offers **Use port N**, which moves the page to a free port in
one click. Untick it to turn it off.

### Host, command line

```sh
teleport host --prometheus                    # http://127.0.0.1:14480/metrics
teleport host --prometheus=127.0.0.1:15000
teleport host-admin config prometheus on      # the system service's setting
teleport host-admin config prometheus 127.0.0.1:15000
teleport host-admin config prometheus off
```

### NixOS

```nix
services.teleport-desktop.prometheus = {
  enable = true;
  port = 14480;   # the default
};
```

With `mode = "system"` (the default) this is the `prometheus` setting in
`/etc/teleport/host.json`, which Settings can override when
`localOverrides` allows it; with `mode = "user"` it is `--prometheus` on
the host's command line.

### Client and relay

```sh
teleport client --prometheus DESKTOP          # http://127.0.0.1:14482/metrics
teleport relay --prometheus                   # http://127.0.0.1:14481/metrics
```

Each prints `PROMETHEUS ADDRESS http://…/metrics` once it listens. An
address needs the `=` (`--prometheus=127.0.0.1:15000`), so that
`--prometheus DESKTOP` still names the desktop. Several
clients on one computer cannot share a port: when 14482 is taken a client
uses the first free one of the next ten (14483–14492) and prints which.

## Ports

| Process | Default | Flag |
|---|---|---|
| host | 127.0.0.1:14480 | `--prometheus[=ADDRESS]` |
| relay | 127.0.0.1:14481 | `--prometheus[=ADDRESS]` |
| client | 127.0.0.1:14482 (then up to 14492) | `--prometheus[=ADDRESS]` |

These ports are not registered anywhere. They are not on the Prometheus
project's [default port allocations](https://github.com/prometheus/prometheus/wiki/Default-port-allocations)
list (whose 9100–10068 block is fully taken; 9464, for example, is the
OpenTelemetry exporter's), nor a common development port, nor one of
Teleport's own (4443 and 4444 UDP, 3478 STUN). If something else on your
computer uses one, give another address: the app's **Use port N**,
`host-admin config prometheus 127.0.0.1:PORT`, the NixOS `port` option, or
`--prometheus=127.0.0.1:PORT`. The defaults are in one place,
`src/prometheus.rs`.

## This computer only

- The address must be `127.0.0.1` (any of 127.0.0.0/8), `[::1]` or
  `localhost`, with a port. Anything else (`0.0.0.0`, a LAN address, a name
  that resolves to anything but loopback) is refused with a plain message
  when the setting is saved, when the host starts, and again on the bound
  socket.
- Requests must name this computer in their `Host:` header (`localhost`,
  `127.x.x.x` or `[::1]`, with or without the port). A web page that
  points its own DNS name at 127.0.0.1 (DNS rebinding) still sends its own
  name and gets `403`.
- `GET` and `HEAD` of `/metrics` only. At most four scrapes are served at
  once; a connection that sends nothing is closed after 10 seconds.
- There is no password because only this computer can connect. So the page
  holds no secrets and nothing that identifies anyone: no addresses, user
  or device names, fingerprints, window titles or pairing codes. Sessions
  and guests are counts; label values come from fixed lists.

To reach the numbers from another computer, run Prometheus (or an agent
that forwards to it) on this one, or tunnel it, for example
`ssh -L 14480:127.0.0.1:14480 host`.

A port that cannot be opened never stops the host, client or relay: it is
logged once (`Prometheus metrics are not available`), and the host's row
in Settings says why.

## Scrape configuration

```yaml
# prometheus.yml, on the same computer
scrape_configs:
  - job_name: teleport-host
    static_configs:
      - targets: ["127.0.0.1:14480"]
  - job_name: teleport-relay
    static_configs:
      - targets: ["127.0.0.1:14481"]
  - job_name: teleport-client
    static_configs:
      - targets: ["127.0.0.1:14482", "127.0.0.1:14483"]
```

The format is Prometheus text 0.0.4 (`Content-Type: text/plain;
version=0.0.4`), which Prometheus accepts when it asks for OpenMetrics.

## Metrics

Every page has `teleport_build_info{version, platform, role}` = 1.
Rates come from counters: frame rate is
`rate(teleport_host_frames_encoded_total[1m])`, bitrate
`8 * rate(teleport_host_encoded_bytes_total[1m])`. Histograms share the
buckets 1, 2.5, 5, 7.5, 10, 16, 25, 33, 50, 100, 250 ms and 1 s.

### Host

| Metric | Type | Meaning |
|---|---|---|
| `teleport_host_uptime_seconds` | gauge | Since the host started |
| `teleport_host_sessions_active{transport}` | gauge | Sessions connected now; `direct`, `relay`, `p2p` |
| `teleport_host_sessions_total{transport}` | counter | Sessions that joined |
| `teleport_host_session_ends_total{reason}` | counter | Sessions that left: `closed`, `disconnected`, `by_host`, `idle`, `owner_left`, `replaced`, `unsupported`, `invalid_input`, `error`, `other` |
| `teleport_host_guests_waiting` | gauge | Guests waiting for approval (Linux) |
| `teleport_host_guests_connected` | gauge | Approved guests connected (Linux) |
| `teleport_host_frames_encoded_total` | counter | Video frames encoded |
| `teleport_host_encoded_bytes_total` | counter | Encoded video bytes |
| `teleport_host_keyframes_total` | counter | Keyframes |
| `teleport_host_encode_duration_seconds` | histogram | Frame into the encoder to its packet (Linux; the macOS/Windows encoders do not report it) |
| `teleport_host_encode_errors_total` | counter | Frames the encoder failed on (Linux FFmpeg) |
| `teleport_host_capture_errors_total` | counter | Capture stopped (macOS, Windows) or had to be recreated (Linux portal) |
| `teleport_host_video_groups_dropped_total` | counter | Video groups clients reported dropping (Linux) |
| `teleport_host_privacy_mode` | gauge | 1 while privacy mode blanks the screens |

### Client

Totals carry over reconnects; `rtt` and `jitter` appear once measured.

| Metric | Type | Meaning |
|---|---|---|
| `teleport_client_connected` | gauge | 1 connected, 0 connecting, reconnecting or stopped |
| `teleport_client_connects_total` | counter | Connections (first and reconnects) |
| `teleport_client_disconnects_total{reason}` | counter | Sessions that stopped: `dropped`, `by_host`, `failed`, `requested`, `settings`, `other` (closing the window counts as `other`) |
| `teleport_client_received_bytes_total` | counter | Video bytes received |
| `teleport_client_frames_received_total` | counter | Video frames received |
| `teleport_client_frames_decoded_total` | counter | Frames decoded |
| `teleport_client_frames_displayed_total` | counter | Frames shown (updated once a second) |
| `teleport_client_video_groups_lost_total` | counter | Video groups skipped for lost or late frames ("video lost") |
| `teleport_client_decoder_recoveries_total` | counter | Decoder flushes after loss |
| `teleport_client_decode_errors_total` | counter | Frames the decoder failed on |
| `teleport_client_stale_frames_total` | counter | Decoded frames too old to show |
| `teleport_client_rtt_seconds` | gauge | Latest control round trip |
| `teleport_client_jitter_seconds` | gauge | Frame interarrival jitter (RFC 3550) from the host's send stamps |
| `teleport_client_decode_duration_seconds` | histogram | Arrival to decoded picture |
| `teleport_client_present_duration_seconds` | histogram | Decoded picture to presentation |
| `teleport_client_end_to_end_seconds` | histogram | Host capture to presentation (clock offset estimated; needs a host that stamps frames) |

### Relay

| Metric | Type | Meaning |
|---|---|---|
| `teleport_relay_connections_total` | counter | Connections that reached the relay |
| `teleport_relay_connections_rejected_total{reason}` | counter | Refused: `key`, `namespace`, `other` |
| `teleport_relay_sessions_active` | gauge | Sessions open now (hosts and clients) |
| `teleport_relay_sent_bytes_total` | counter | Bytes sent, with QUIC overhead |
| `teleport_relay_received_bytes_total` | counter | Bytes received, with QUIC overhead |

## Cost

Measuring is the counters the host and client keep anyway, plus a few
atomic additions per frame. A scrape reads them on the Tokio runtime and
never waits for the capture, encode or render threads.
