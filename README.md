# Jankyard Studio

Effective and simple audio-vider recorder for Linux, based on GStreamer scrcpy and ffmpeg.

![interface](interface.jpg)

## why?

My OBS setup was too performance-expensive, encoded video to unwanted codecs on CPU with drop-frames, jitter and could not save settings of my webcams. So I wondered of something like hardware studio recorders: simple and reliable.

This recorder can record multiple sources: webcams (v4l2), screen (X11, currently), camera of android phone (with android-companion app, that streams camera with camera2 API) and screen (with scrcpy). As everything is already pre-encoded: webcams are usually with MJPEG, android devices ‒ with hardware h264 encoding, no additional encoding takes place, but all sources are synchronized by start and end timecodes, which could be used for later timeline synchronization (at least in davinci resolve).

For synchronization preview, there is a test mode, which muxes a recorded fragment as video grid.

All sources are kept by their unique system identifiers (webcam name, adb id etc.) and their settings are stored inside the session file.

Currently there are 3 modes of monitoring: videos/audio meters grid, single source for fine tweaking and just health monitoring.

## Dependencies

### Runtime binaries and libraries

The Linux executable uses GTK 4 and GStreamer 1.x. Install these GStreamer elements/plugins:

- `v4l2src`, `ximagesrc`, and `jackaudiosrc` for camera, X11 screen, and JACK capture.
- `qtmux`, `qtdemux`, `wavenc`, `matroskamux`, `h264parse`, `tee`, and `appsink` for recording and preview. Robust MOV recording also needs the `qtmux` properties `reserved-max-duration`, `reserved-moov-update-period`, and `reserved-bytes-per-sec`, plus seekable file output.
- `vp8enc` and an H.264 decoder (`avdec_h264` from gst-libav, or another compatible decoder) for the applicable preview and playback paths. VP9 decoding can be used as a scrcpy fallback.

The external command-line tools are `ffmpeg` (with `libx264` and AAC encoding for Grid test output), `v4l2-ctl` (from v4l-utils), `adb` (Android Debug Bridge), and `scrcpy`. Android tools are only needed for Android sources; FFmpeg is needed for Grid test output. JACK capture also requires a running JACK-compatible server and connected inputs.

For a prebuilt release, install the runtime dependencies for your distribution, unpack the matching Linux release bundle, and run `./junkyard-studio` from the extracted directory. Keep `junkyard-studio-companion.apk` beside the executable for automatic Android companion installation; alternatively install the APK separately with `adb install`. The Android companion uses application ID `com.junkyard.studio.companion`; changing it means it installs separately from older `dev.videorecorder.companion` builds.

#### Arch Linux

Install the runtime dependencies with pacman:

```sh
sudo pacman -S gtk4 gstreamer gst-plugins-base gst-plugins-good gst-plugins-bad gst-libav ffmpeg v4l-utils android-tools scrcpy jack2
```

#### Debian and Ubuntu

Install the runtime dependencies with apt:

```sh
sudo apt update
sudo apt install libgtk-4-1 gstreamer1.0-tools gstreamer1.0-plugins-base gstreamer1.0-plugins-good gstreamer1.0-plugins-bad gstreamer1.0-libav ffmpeg v4l-utils adb scrcpy libjack-jackd2-0 jackd2
```

Some Debian/Ubuntu releases do not provide `scrcpy` or FFmpeg's `libx264` in their enabled repositories. Use the distribution's documented repository/package source for those components; avoid mixing packages from unrelated releases.

#### Other distributions

Use your distribution's package manager to install GTK 4, GStreamer 1.x with the plugin sets providing the elements listed above, FFmpeg with `libx264` and AAC, v4l-utils, and (when using JACK) a JACK server. For Android sources, also install Android platform-tools and scrcpy. Package names vary. Fedora-family distributions commonly use DNF; openSUSE uses Zypper. If a required GStreamer element is missing, install the corresponding “good”, “bad”, or libav plugin package, then verify it with `gst-inspect-1.0 ELEMENT_NAME` (for example, `gst-inspect-1.0 jackaudiosrc`).

### Building from source

Building the desktop application additionally requires Rust/Cargo, a C toolchain, pkg-config, and the GTK 4 and GStreamer development packages (including GStreamer app/video development headers). On Debian/Ubuntu these are provided by `build-essential`, `pkg-config`, `libgtk-4-dev`, `libgstreamer1.0-dev`, and `libgstreamer-plugins-base1.0-dev`; install the corresponding `-devel` packages on RPM-based distributions. Building the Android companion also requires a JDK 17 and Android SDK Platform/Build-Tools 36.

### Android companion and release builds

- To build the development companion APK, install Android SDK Platform/Build-Tools 36 and accept their licenses, then run `(cd android && ./gradlew :app:assembleDebug)`. For local use, set `ANDROID_APP_APK` to that APK or copy it beside the executable as `junkyard-studio-companion.apk`. The release bundle script builds the release APK and places it beside the recorder executable. On first use, the recorder installs the APK, opens the phone app, and requests camera permission. Authorize USB debugging. GStreamer must have an H.264 decoder for this source.
- Release preparation: configure `ANDROID_KEYSTORE_FILE`, `ANDROID_KEYSTORE_PASSWORD`, `ANDROID_KEY_ALIAS`, and `ANDROID_KEY_PASSWORD` in the build environment, then run `scripts/package-linux.sh`. It selects JDK 17 from `JAVA_HOME` or common Linux JDK 17 paths, then creates `dist/junkyard-studio-<version>-linux-x86_64/` with the optimized recorder (`junkyard-studio`), signed Android companion APK, and this README. Set `JAVA_HOME` to a JDK 17 installation if it is not found automatically. Do not commit the Android keystore or passwords. The bundle still relies on host GTK4/GStreamer libraries and plugins, FFmpeg, `adb`, `scrcpy`, and `v4l2-ctl`; use a distro package, Flatpak, or AppImage if those also need to be bundled.
- The local stream protocol uses a 16-byte big-endian handshake (`VRCAM001`, version, width, height, FPS), followed by 16-byte packet headers (type, flags, PTS in nanoseconds, payload size) and H.264 access units. It is served only on the phone's loopback TCP port 27643 and reached through a temporary ADB forward.

## Known limitations

- Filename masks accept `/` in the text entry and show `$date`, `$time`, `$datetime`, `$take`, and `$source` tokens, but mask expansion and per-source output paths are not implemented. Recording still creates the selected output folder before writing.
- Phone controls are listed, but selected camera/size/FPS/zoom/torch widgets are not yet wired to live scrcpy process restarts. scrcpy itself has no manual ISO/shutter/WB controls.
- The local Android companion currently selects the rear camera when available, streams up to 1280x720 at 30 fps, and exposes no camera controls. Its build/runtime flow has not yet been validated on a physical phone.
- WAV files carry no embedded timecode (placement is in the manifest only). Drift fits span the whole take (bounded memory by decimation) and tests cover synthetic ppm skew with arrival jitter over 3 h, PTS resets and native remux frame preservation. Short takes give noisy ppm numbers (a few ms of arrival jitter over 17 s reads as ±150 ppm); the values become meaningful on long takes. Physical two-hour drift and Resolve interoperability of the native `.mov` still need a real long-take check. scrcpy emits frames only when the screen changes, so a static display shows gaps in the file; that is not frame loss.
