# video-recorder

Rust/GTK4 + GStreamer preview and synchronized multi-source recorder (Linux).

## Current source-monitor sprint

- Monitor-only setup previews available V4L2 cameras, X11 desktop capture, and JACK audio metering. Preview pipelines are warmed independently on a shared GStreamer clock; video/audio PTS and segment running-time are shown per source.
- Camera setup probes V4L2 capture modes and controls with `v4l2-ctl`. Supported boolean, menu, and numeric controls are rendered directly; white balance and focus apply the selected manual value when automatic mode is disabled, while exposure refreshes and preserves the camera's current exposure value. Controls with a reported device default include a reset button. Camera format, available FPS, and resolution choices are applied to the active capture.
- The GTK interface is built in `src/ui.rs`: an expandable active-source controls panel, auto-filtered camera format/FPS/resolution selectors, a multi-source preview grid, output-folder chooser, and a compact add/record bar. Filename-mask editing is still a UI mockup and does not change output naming. The take counter advances when recording stops.
- File → Save session / Load session stores a versioned JSON collection of source types, stable identifiers, enabled state, camera mode, and V4L2 control values. V4L2 sources are identified by their reported name and Android sources by their adb serial. Missing or failed sources load disabled and can be retried with the source enable toggle.
- Source integrations live in `src/sources/` (GStreamer capture, JACK, V4L2 controls, scrcpy, and DroidCam); recording and File-menu actions live in `src/actions/`. `ui.rs` wires these modules to widgets and owns preview tile rendering/update.
- Android 12+ camera discovery uses scrcpy capabilities, but scrcpy lacks manual ISO, shutter, and white-balance APIs. DroidCam is available for connected ADB phones as a direct JPEG stream, bypassing the DroidCam CLI and V4L2 loopback; the DroidCam phone app must be running and ADB authorized.
- Android 8+ phones also expose a local companion-app camera source. The app uses Camera2 and MediaCodec H.264, streamed over an ADB-forwarded local socket and decoded with GStreamer; the recorder launches it and installs the debug APK when it is available.
- Recording adds separate per-source branches to the already warm source tee, using Matroska/VP8 for video and WAV for JACK audio. The recorder checks output writability and requires at least 5 GiB free before start. No files are created in monitor-only setup.

## Requirements

- Linux/X11, Rust, GTK4 development libraries, GStreamer 1.x plus `v4l2src`, `ximagesrc`, `jackaudiosrc`, `vp8enc`, `matroskamux`, `wavenc`, `h264parse`, `tee`, and `appsink` plugins.
- `v4l2-ctl` for webcam capability/control discovery; `adb` and `scrcpy` for supported Android camera/display discovery.
- Scrcpy video playback requires GStreamer H264 decoding (preferred) or VP9 decoding. Install `gstreamer1.0-libav` or `gstreamer1.0-plugins-bad` for H264; the app reports missing decoders before starting a scrcpy source.
- `adb` and GStreamer `jpegdec` are required for DroidCam capture. The recorder creates a temporary ADB forward to the phone's DroidCam service on port 4747 and decodes the JPEG stream directly. No DroidCam CLI or V4L2 loopback module is needed; the phone's DroidCam app must be running.
- To build the companion APK, install Android SDK Platform/Build-Tools 36 and accept their licenses, then run `(cd android && ./gradlew :app:assembleDebug)`. Start the recorder and select the local camera app source; it installs the debug APK on first use, opens the phone app, and requests camera permission. Alternatively install it with `adb install` or set `ANDROID_APP_APK`. Authorize USB debugging. GStreamer must have an H.264 decoder for this source.
- The local stream protocol uses a 16-byte big-endian handshake (`VRCAM001`, version, width, height, FPS), followed by 16-byte packet headers (type, flags, PTS in nanoseconds, payload size) and H.264 access units. It is served only on the phone's loopback TCP port 27643 and reached through a temporary ADB forward.

## Debugging

Run with `RUST_LOG=debug cargo run` to log source discovery, V4L2/scrcpy commands, control interactions, GStreamer pipeline setup, preview startup, and recording lifecycle. Set `GST_DEBUG=2` as well to enable GStreamer-native diagnostics.

V4L2 exposure time can limit the achievable frame rate: on standard V4L2 exposure-absolute controls, one unit is typically 100 µs, so an exposure longer than the frame interval necessarily lowers the maximum FPS. Device-specific control implementations may differ.

## Known limitations

- Filename masks accept `/` in the text entry and show `$date`, `$time`, `$datetime`, `$take`, and `$source` tokens, but mask expansion and per-source output paths are not implemented. Recording still creates the selected output folder before writing.
- Phone controls are listed, but selected camera/size/FPS/zoom/torch widgets are not yet wired to live scrcpy process restarts. scrcpy itself has no manual ISO/shutter/WB controls; adjust those in the DroidCam phone app.
- The local Android companion currently selects the rear camera when available, streams up to 1280x720 at 30 fps, and exposes no camera controls. Its build/runtime flow has not yet been validated on a physical phone.
- Android 10 camera streaming is not supported by scrcpy. DroidCam capture depends on ADB authorization and a running phone app; network-mode connections are not exposed.
- Long-session drift, CFR behavior, Resolve import, and performance/thermal limits are not yet validated. Treat this as an initial recording prototype, not a two-hour-certified recorder.
