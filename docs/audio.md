# Audio

## Desktop audio

Desktop audio is off by default. On Linux, start the host with `--audio-source YOUR_OUTPUT.monitor`
(`pactl list short sources` lists them; only `.monitor` names are accepted,
never a microphone). By default the host sends 10 ms stereo Opus packets,
one per MoQ group. The client times them by sequence number with an adaptive
playout delay and conceals missing ones (docs/review-2026-10.md, M8). **Audio** in the session
toolbar or `--mute` mutes playback.

### Windows and macOS direct hosts

Add `--audio` to the [direct host command](../README.md#direct-host-preview)
to share system playback, including notifications, with the authenticated
viewer. Windows uses WASAPI loopback on the default multimedia output.
macOS 13 or later uses ScreenCaptureKit and requires Screen & System Audio
Recording permission. Allow access and reconnect if the first attempt
times out. Neither host opens a microphone for desktop audio.

Direct hosts send 48 kHz stereo Opus at 128 kbit/s in 10 ms packets.
To check playback, play a test tone in another application on the host
and listen on the viewer. Disconnect, restart the host without `--audio`
and verify the viewer no longer hears the tone.

### Linux host quality (G21)

| Option | Host (default for clients) | Client (this session) |
| --- | --- | --- |
| Opus bitrate | `--audio-bitrate 64\|96\|128\|192\|256\|510` (128) | `--audio-bitrate`, launcher **Audio:** |
| Uncompressed | `--audio-format pcm` (opus) | `--audio-format pcm`, launcher **Audio: PCM** |
| Speaker layout | `--audio-channels 2\|6\|8` (2) | `--audio-channels` |

F8 shows the negotiated audio format. The Opus bitrate applies to the
whole stream. PCM carries uncompressed 48 kHz interleaved S16LE samples,
with one 10 ms frame per MoQ group. A late or missing PCM packet becomes
silence, so PCM works best on clean links.

| Layout | `--audio-channels` values | PCM bytes per 10 ms | PCM payload rate |
| --- | --- | ---: | ---: |
| Stereo | `2` or `stereo` | 1,920 | 1.536 Mbps |
| 5.1 | `6` or `5.1` | 5,760 | 4.608 Mbps |
| 7.1 | `8` or `7.1` | 7,680 | 6.144 Mbps |

### Surround playback

Select a host output monitor and client speaker configuration that match
the content. For a 5.1 monitor, add `--audio-channels 6` to the client
command. To set the default for compatible clients, use the same option
on the host. A stereo source has no independent rear channels. The local
audio system may downmix playback if the output device has fewer speakers.

The first client chooses the session layout. For surround, the host
captures the monitor once and publishes both the requested stream and
a stereo downmix. Later native clients can select `--audio-channels 2`
to hear the downmix. A viewer requesting a different surround layout gets
the existing layout. Web and older clients keep using the stereo `opus`
or `pcm` tracks. Older hosts without surround support always use stereo.

Native surround uses the `opus-surround` or `pcm-surround` track.
Opus uses channel mapping family 1. PCM channel order is front left,
front right, center, LFE, rear left, rear right, then side left and side
right for 7.1. The microphone remains mono.

### Measurements and tests

The stereo test `pcm_and_opus_end_to_end_latency` in
`tests/audio_latency.rs` measured 66.6–74.6 ms for Opus and 64.5–71.1 ms
for PCM over a clean link, with no dropouts in two interleaved runs.
With 10 ms delay and 2% loss, Opus measured 78.1–85.8 ms with no dropouts
and PCM measured 79.1–81.4 ms with 11–22 dropouts in 12 seconds.

The test below uses a generated audio source and checks playback through
MoQ and GStreamer for both surround formats and the stereo downmix.
It checks sample rate, channel count, speaker mask and frame size.
Physical speaker routing and surround latency need a listening test on
the intended output device.

```sh
nix develop --command cargo test --locked --bin teleport surround_and_legacy_stereo_round_trip_from_one_capture -- --ignored
```

## Microphone (G20)

The client can send its microphone to the host, where applications such as
Discord or a game record it from an input named **Teleport Microphone**.

- Host: `teleport host --microphone` (NixOS: `services.teleport-desktop.microphone`).
  It needs PipeWire (`pw-cli`, included in the Nix package). The host offers
  it to its owner's devices, and to an invited guest only with the guest's
  **microphone** permission (off by default, docs/guests.md): applications
  on the host hear the virtual microphone as the host user's own voice, so
  a guest's voice there could speak for you in a call.
- One virtual microphone, one session at a time: the first session that
  sends its microphone keeps it until it stops, leaves or loses the
  permission; another session's microphone is refused meanwhile (with a
  notice), even an owner's.
- Client: `teleport client --mic`, or **Microphone on** in the launcher's
  connection settings. `--mic-muted` starts muted; **Ctrl+Alt+V**
  (Control+Option+V on macOS) mutes and unmutes; F8 shows the state. On
  Linux `--mic-device NAME` picks a PulseAudio/PipeWire source (`pactl list
  short sources`); otherwise the default input is used (`osxaudiosrc` on
  macOS).

The client sends 10 ms mono Opus (voice mode, 48 kbit/s, in-band FEC) on the
`microphone` track; nothing is sent while muted. The host plays it with the
same sequence-timed playout and packet-loss concealment as desktop audio.

### The virtual microphone

While a client's microphone is on, the host creates two PipeWire objects:

- a null sink, "Teleport microphone feed" (`teleport_microphone_sink.PID.N`),
  which the client's audio is played into, never anywhere else (the stream
  may not fall back or move to another device);
- a loopback whose output is an `Audio/Source`, "Teleport Microphone"
  (`teleport_microphone.PID.N`), the device applications record.

Both have the lowest session priority, so PipeWire never makes them the
default while a real device exists. A `pw-cli` child of the host owns them;
they are removed at session end, when the host exits, and when it crashes
(the child gets a parent-death signal). A host started with `--microphone`
also removes any left by a host process that no longer runs.

### Echo cancellation

When the host also streams its audio, the client's speakers can feed its own
microphone, and the host would hear itself. `--echo-cancel` (launcher: **Mic
on, echo cancel**) cancels that echo with WebRTC's canceller (GStreamer
`webrtcdsp`, fed by a `webrtcechoprobe` in the desktop-audio player). It is
off by default, because it also cuts much of your own speech while host audio
plays (below) and headphones need none. It is used only where
the plugins exist (in the Nix package on Linux; on macOS when the GStreamer
build includes them). Noise suppression and gain control are left to the
application on the host.

Measured (`microphone_echo_cancellation` in tests/audio_latency.rs): with
the client's playback (a continuous 440 Hz tone) looped digitally into its
microphone, the echo drops from −23 dBFS to −65…−90 dBFS (42–67 dB, four
runs). Double talk is weak: while that tone plays, only 0–6 of 12 short
near-end ticks got through (WebRTC's suppressor; delay-agnostic mode and
higher suppression levels were worse). With the far end silent all 12 get
through. Use it on speakers only; with headphones leave it off (the default).

### Measurements

`microphone_end_to_end_latency` (tests/audio_latency.rs) plays a tone with a
tick every 500 ms into the client's microphone (a null sink), and records it
and the host's virtual microphone. It also checks that a stale virtual
microphone is removed at host start, that a session end and a killed host
remove theirs, and that no default device changes. Results are in
docs/review-2026-10.md (R18).

### Limits

- Mono only; the virtual microphone is stereo with equal channels.
- The host side needs PipeWire (not PulseAudio alone).
- A real macOS microphone and Discord on the host were not tested.
