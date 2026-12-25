# video-recorder

Rust/GTK4 + GStreamer preview and synchronized multi-source recorder (Linux).

## Current source-monitor sprint

- Monitor-only setup previews available V4L2 cameras, X11 desktop capture, and JACK audio metering. Preview pipelines are warmed independently on a shared GStreamer clock; video/audio PTS and segment running-time are shown per source.
- Camera setup probes V4L2 capture modes and controls with `v4l2-ctl`. Supported boolean, menu, and numeric controls are rendered directly; white balance and focus apply the selected manual value when automatic mode is disabled, while exposure refreshes and preserves the camera's current exposure value. Controls with a reported device default include a reset button. Camera format, available FPS, and resolution choices are applied to the active capture.
- The GTK interface is built in `src/ui.rs`: an expandable active-source controls panel, auto-filtered camera format/FPS/resolution selectors, a multi-source preview grid, output-folder chooser, and a compact add/record bar. Filename-mask editing is still a UI mockup and does not change output naming. The take counter advances when recording stops.
- File → Save session / Load session stores a versioned JSON collection of source types, stable identifiers, enabled state, camera mode, and V4L2 control values. V4L2 sources are identified by their reported name and Android sources by their adb serial. Missing or failed sources load disabled and can be retried with the source enable toggle.
- Source integrations live in `src/sources/` (GStreamer capture, JACK, V4L2 controls, scrcpy, and DroidCam); recording and File-menu actions live in `src/actions/`. `ui.rs` wires these modules to widgets and owns preview tile rendering/update.
- Android 12+ camera discovery uses scrcpy capabilities, but scrcpy lacks manual ISO, shutter, and white-balance APIs. Android 10 remains listed as a DroidCam path. DroidCam OBS requires its own app/plugin to start and expose a V4L2 virtual camera (v4l2loopback); the recorder discovers this feed rather than embedding/controlling the proprietary plugin.
- Recording adds separate per-source branches to the already warm source tee, using Matroska/VP8 for video and WAV for JACK audio. The recorder checks output writability and requires at least 5 GiB free before start. No files are created in monitor-only setup.

## Requirements

- Linux/X11, Rust, GTK4 development libraries, GStreamer 1.x plus `v4l2src`, `ximagesrc`, `jackaudiosrc`, `vp8enc`, `matroskamux`, `wavenc`, `tee`, and `appsink` plugins.
- `v4l2-ctl` for webcam capability/control discovery; `adb` and `scrcpy` for supported Android camera/display discovery.
- DroidCam use is external: install/configure DroidCam OBS and provide an active V4L2 virtual device. It is not a direct plugin/library dependency.

## Debugging

Run with `RUST_LOG=debug cargo run` to log source discovery, V4L2/scrcpy commands, control interactions, GStreamer pipeline setup, preview startup, and recording lifecycle. Set `GST_DEBUG=2` as well to enable GStreamer-native diagnostics.

V4L2 exposure time can limit the achievable frame rate: on standard V4L2 exposure-absolute controls, one unit is typically 100 µs, so an exposure longer than the frame interval necessarily lowers the maximum FPS. Device-specific control implementations may differ.

## Known limitations

- Filename masks accept `/` in the text entry and show `$date`, `$time`, `$datetime`, `$take`, and `$source` tokens, but mask expansion and per-source output paths are not implemented. Recording still creates the selected output folder before writing.
- Phone controls are listed, but selected camera/size/FPS/zoom/torch widgets are not yet wired to live scrcpy process restarts. scrcpy itself has no manual ISO/shutter/WB controls; use DroidCam for those settings.
- Android 10 camera streaming is not supported by scrcpy. DroidCam V4L2 handoff depends on an available/configured v4l2loopback device and is not tested on this host.
- Long-session drift, CFR behavior, Resolve import, and performance/thermal limits are not yet validated. Treat this as an initial recording prototype, not a two-hour-certified recorder.
