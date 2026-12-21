# Native HDR presentation (macOS implementation, hardware verification pending)

## Experimental GPU-resident SDR video

The direct FFmpeg backend automatically tries Metal for H.264 and H.265
8-bit SDR 4:2:0 when the hardware probe selects VideoToolbox. The presenter
checks for IOSurface-backed NV12, limited-range BT.709 color metadata and
left or centered chroma. Unsupported frames, import errors and persistent
drawable failures in a focused window switch that window to SDL upload.
Minimizing a window preserves the native path. Check F8 for the active path.

Use `TELEPORT_MAC_GPU_VIDEO=0 ./result/bin/teleport` to force SDL upload.
Setting the variable to `1` explicitly requests Metal for other supported
VideoToolbox decoders, including the legacy backend selected with
`TELEPORT_VIDEO_BACKEND=gstreamer`. That backend checks the pinned
`GstCoreVideoMeta` layout and reports unsupported imports as errors.
Software decoding, software rendering, headless mode and HDR keep their
existing paths.

Metal imports both planes without a video CPU copy. The shader expands
limited-range YUV and applies the BT.709 matrix. It preserves the desktop's
display-referred RGB values on an sRGB-tagged `BGRA8Unorm` layer, matching
the SDL path. This avoids the floating-point HDR target and its extra color
conversions. At most three submitted frames retain their decoder sample and
CoreVideo wrappers until GPU completion.

The main window reuses an immutable toolbar or reveal-strip texture between
changes to the controls, latency label, theme or drawable scale. Dynamic UI
panels still use SDL readback and Metal upload. Input, UI and network processing
still use the CPU.

Physical Mac testing is pending. Compare both codecs at 720p, 1080p and native
resolution at 60 fps against the same session with Metal disabled. Check F8,
Activity Monitor CPU, grayscale, saturated colors and fine colored text.
Exercise Retina resizing, fullscreen, display changes, minimize and restore,
sleep and wake, toolbar and stats, repeated reconnects and stream switches.
A Darwin type-check cannot verify Metal shader compilation, colors or latency.

On a Mac with a Metal device, compile the real shader pipelines and run the
separate surface lifetime test:

```sh
nix develop --command cargo test --bin teleport metal_desktop_and_hdr_pipelines_compile -- --ignored
nix develop --command env TELEPORT_MAC_GPU_VIDEO=1 cargo test --test mac_surface -- --ignored
```

The second test checks both codecs, IOSurface backing, and retained pixel-buffer ownership
after decoder destruction. It does not create a Metal drawable or validate colors.

`src/hdr_present.rs` is a native SDL2/Metal presenter. It does not make the existing
SDL RGB24 renderer HDR, and must only be selected for a genuinely HDR frame whose
color metadata has been checked upstream. H.265 or a ten-bit format alone is not
evidence of HDR. Linux native HDR presentation is not implemented by this module;
request an SDR stream instead. A client-side SDR tone mapper is not implemented.

## Integration contract

Create `HdrPresenter::new(canvas.window())` on the macOS main thread **after** the
SDL renderer has been created. It attaches a second SDL Metal view to the same
native window. That view occupies the full window; it presents the video and the
UI together. No separate window or SDL3 event loop is introduced.

`present(frame, desktop_rect, overlays, window_size)` accepts:

- `P010Frame`: even width/height, separate borrowed Y and interleaved UV byte
  planes, and byte strides. Ten-bit samples are left-aligned in little-endian
  16-bit words. Input must be **limited-range BT.2020 non-constant-luminance YUV,
  ST 2084/PQ with centered (`chroma-site=jpeg`) chroma**. The media decoder
  normalizes and validates that chroma siting. Input is not valid for HLG,
  full-range YUV, left-sited chroma, or untagged SDR.
- `desktop_rect` and `window_size` use physical SDL render-output pixels.
  The client computes this rectangle before rounding to logical window points,
  so a one-pixel margin remains possible on Retina displays. Pointer mapping
  converts the logical event position to the same physical coordinates.
- `Overlay`: small straight-alpha RGBA8/sRGB UI surfaces, in painting order.
  Each has a destination rectangle in drawable pixels, a source pixel width
  and height, and a byte stride. Opaque toolbar and stats panels are the
  simplest correct sources. If the SDL render target contains premultiplied
  alpha, unpremultiply before submission or capture opaque panel regions.

Continue drawing the existing toolbar/stats with SDL, but skip RGB24 video upload
and video drawing in HDR mode. Read back only the relevant UI panel rectangles,
using physical SDL render-output coordinates on Retina displays. Use each
readback rectangle directly as its overlay destination. Call the Metal presenter
after SDL composition.
Do not call `canvas.present()` afterward, create another SDL renderer afterward,
or show an uncomposited UI panel underneath the covering Metal view. Cached UI
readbacks can be reused until their contents change.

The SDL Cocoa Metal view deliberately returns `nil` from `hitTest:`, allowing the
existing SDL window to receive pointer input. Key handling, input-release behavior,
toolbar hit testing, monitor switching and video-generation barriers remain the
caller's responsibility. The presenter keeps a cloned SDL window handle alive.

## HDR color and GPU path

The CPU uploads P010 planes into `R16Unorm` and `RG16Unorm` Metal textures. A shader
performs limited-range expansion, BT.2020 non-constant-luminance YUV-to-RGB and the
ST 2084 inverse transfer function. **There is no eight-bit RGB intermediate.**

The presentation target is `RGBA16Float`, tagged with extended-linear BT.2020 and
configured with `wantsExtendedDynamicRangeContent = true`. Video values are
absolute PQ luminance divided by **203 cd/m² reference white**: SDR white becomes
1.0, a 1,000-nit highlight approximately 4.926, and a 10,000-nit highlight
approximately 49.261. macOS then maps this EDR-relative representation according
to the display's current brightness/headroom. This is a fixed reference-white
policy, not a claim that the screen emits exactly 203 cd/m² for value 1.0.

UI sRGB values are linearized and converted from BT.709 primaries to BT.2020
primaries before alpha composition. UI white is 1.0, so ordinary UI is not made
artificially HDR-bright.

The current implementation does **not** install `CAEDRMetadata` tone-mapping
metadata. It preserves values above 1.0, but highlights above the display's current
headroom may clip. It must not be described as mastering-metadata-aware or as
providing complete HDR10 display mapping. Any future tone mapper needs accurate
stream metadata and independent reference-image validation.

Three reusable Y/UV texture sets bound in-flight storage. A texture is not written
again until its previous GPU command completes. UI textures are currently
allocated per presentation; caching and end-to-end latency benchmarking remain
follow-up work. This initial implementation is CPU-uploaded P010, not a zero-copy
VideoToolbox/IOSurface renderer.

## Capability and failure handling

Creation and each presentation query the window's current
`NSScreen.maximumExtendedDynamicRangeColorComponentValue`. Headroom must exceed
1.0 before output is reported as HDR. A bounded three-second startup grace period
allows initial drawables to activate EDR; during this period headroom of 1.0
returns `DrawableUnavailable`, even if a warmup drawable was submitted. Persistent
SDR headroom then returns a clear error. A screen move or brightness change can
remove headroom after HDR starts; that returns an error immediately. The caller
can offer a reconnection requesting an SDR stream. A genuinely unavailable Metal
drawable also returns `DrawableUnavailable`. Neither case counts as a presented
HDR frame. Do not downgrade TLS trust or change portal permissions on any failure.

The code needs macOS-target dependencies `objc2 = 0.6.3` and `objc2-foundation`,
`objc2-metal`, `objc2-quartz-core`, `objc2-core-graphics` at `0.3.2`. This avoids the
deprecated `metal`/`objc` binding family. An isolated presenter crate passed
`cargo check --target aarch64-apple-darwin` and target Clippy with `-D warnings`
on Linux using the official Rust 1.95 compiler and matching Apple target standard
library. This checks the Apple Rust
binding types without linking or running them. Linux tests cover buffer bounds
and PQ reference arithmetic, **not** Apple API linkage, Metal shader compilation
or real HDR output.

## Required Mac acceptance checks

1. Build/check on Apple Silicon macOS, including strict clippy and Metal shader
   compilation at runtime. Verify the native window/toolbar/input still work.
2. Use an HDR-capable display with current EDR headroom above 1.0. Record display
   model, settings, OS version, selected decoder and measured headroom.
3. Present a tagged BT.2020/PQ reference pattern with 203-, 400- and 1,000-nit
   patches. Verify values above SDR white survive decoding and presentation;
   compare against a known-good HDR reference renderer or measurement instrument.
   An SDR screenshot alone cannot prove HDR output.
4. Check neutral grayscale, saturated BT.2020 colors, PQ black and limited-range
   code values. Check sRGB toolbar color/brightness against the SDR client.
5. Test Retina resizing, full screen, moving between SDR/HDR monitors, minimized
   windows, sleep/wake, stats overlay, monitor switching and reconnect. Confirm
   that unsupported headroom never leaves a falsely labeled HDR session.
6. Measure CPU/GPU cost and frame latency before claiming a low-latency HDR path.

No reboot, logout, display-profile mutation, compositor replacement or local
service restart is needed to inspect or build this presenter.

## Primary references

- [SDL2 Metal view creation](https://wiki.libsdl.org/SDL2/SDL_Metal_CreateView) and
  [layer access](https://wiki.libsdl.org/SDL2/SDL_Metal_GetLayer).
- [SDL Cocoa Metal view implementation](https://github.com/libsdl-org/SDL/blob/SDL2/src/video/cocoa/SDL_cocoametalview.m), including pass-through hit testing.
- [Apple: performing your own tone mapping](https://developer.apple.com/documentation/metal/performing-your-own-tone-mapping), covering floating-point EDR targets and linear color spaces.
- [Apple: EDR content](https://developer.apple.com/documentation/quartzcore/cametallayer/wantsextendeddynamicrangecontent) and [EDR metadata](https://developer.apple.com/documentation/quartzcore/cametallayer/edrmetadata), including clipping when tone-mapping metadata is absent.
- [Apple: Explore HDR rendering with EDR](https://developer.apple.com/videos/play/wwdc2021/10161/).
- [Maintained QuartzCore bindings](https://docs.rs/objc2-quartz-core/0.3.2/objc2_quartz_core/struct.CAMetalLayer.html) and [Metal bindings](https://docs.rs/objc2-metal/0.3.2/objc2_metal/).
