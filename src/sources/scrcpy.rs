use std::{
    fs::File,
    io::{self, BufRead},
    os::fd::{AsRawFd, FromRawFd},
    process::{Child, Command, Stdio},
    sync::{Arc, Mutex},
    thread::{self, JoinHandle},
};

use gstreamer as gst;

use crate::sources::{SourceKind, phonecam};

#[derive(Clone)]
pub struct Config {
    pub serial: String,
    pub fps: u32,
}

pub struct Running {
    serial: String,
    pub codec: &'static str,
    pub child: Child,
    pub feeder: JoinHandle<()>,
    pub logger: JoinHandle<()>,
    pub read_fd: i32,
    failure: Arc<Mutex<Option<String>>>,
}

pub struct NativeRecording {
    child: Option<Child>,
    loggers: Vec<JoinHandle<()>>,
    path: std::path::PathBuf,
    codec: &'static str,
    failure: Arc<Mutex<Option<String>>>,
    process_started: std::time::Instant,
    capture_started: Arc<Mutex<Option<std::time::Instant>>>,
}

/// scrcpy's server logs this right after it has created the virtual display that
/// feeds the phone encoder, i.e. at the moment the recording's first frame
/// (PTS 0 in the native MKV) is produced. `--verbosity=debug` is required.
fn is_capture_start_marker(line: &str) -> bool {
    line.contains("[server]") && line.contains("Display: using")
}

pub fn discover_sources() -> Vec<SourceKind> {
    let output = match Command::new("adb").args(["devices", "-l"]).output() {
        Ok(output) if output.status.success() => output,
        Ok(output) => {
            log::warn!(
                "adb devices failed ({}): {}",
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            );
            return Vec::new();
        }
        Err(error) => {
            log::debug!("adb is unavailable; skipping Android sources: {error}");
            return Vec::new();
        }
    };

    let mut sources = Vec::new();
    for line in String::from_utf8_lossy(&output.stdout).lines().skip(1) {
        let mut columns = line.split_whitespace();
        let Some(serial) = columns.next() else {
            continue;
        };
        if columns.next() != Some("device") {
            log::debug!("Ignoring non-ready adb device row: {line}");
            continue;
        }
        log::info!("Discovered Android device '{serial}'");
        let sdk = match Command::new("adb")
            .args(["-s", serial, "shell", "getprop", "ro.build.version.sdk"])
            .output()
        {
            Ok(result) if result.status.success() => {
                String::from_utf8_lossy(&result.stdout).trim().to_string()
            }
            Ok(result) => {
                log::warn!(
                    "adb SDK query failed for '{serial}' ({}): {}",
                    result.status,
                    String::from_utf8_lossy(&result.stderr).trim()
                );
                String::new()
            }
            Err(error) => {
                log::warn!("Could not query SDK for adb device '{serial}': {error}");
                String::new()
            }
        };
        let sdk = sdk.parse::<u32>().unwrap_or_default();
        let model = columns
            .find_map(|column| column.strip_prefix("model:"))
            .unwrap_or(serial);
        let phone_name = format!("{model} ({serial})");
        if sdk >= phonecam::MIN_SDK {
            sources.push(SourceKind::PhoneCameraApp {
                serial: serial.to_string(),
                name: format!("{phone_name} · local camera app"),
            });
        }
        sources.push(SourceKind::PhoneDisplay {
            serial: serial.to_string(),
            name: format!("{phone_name} · display"),
        });
    }
    sources
}

pub fn display_config(serial: &str) -> Config {
    Config {
        serial: serial.to_string(),
        fps: 30,
    }
}

pub fn pipeline_description(read_fd: i32) -> String {
    format!(
        "fdsrc fd={read_fd} ! matroskademux name=scrcpy_demux scrcpy_demux.video_0 ! tee name=recording_tee recording_tee. ! queue ! decodebin name=scrcpy_decodebin ! queue max-size-time=1000000000 max-size-buffers=0 max-size-bytes=0 ! identity name=scrcpy_input_rate ! videoconvert ! video/x-raw,format=RGBA ! tee name=capture_tee capture_tee. ! queue leaky=downstream max-size-buffers=1 ! appsink name=preview_sink max-buffers=1 drop=true sync=true"
    )
}

pub fn launch(config: &Config) -> Result<Running, String> {
    let (mut args, codec) = common_args(config)?;
    log::info!(
        "Selected scrcpy video codec '{codec}' for '{}' (encoding is performed by the phone)",
        config.serial
    );
    args.extend([
        "--no-window".into(),
        "--no-audio".into(),
        "--verbosity=error".into(),
        "--record=/dev/stdout".into(),
        "--record-format=mkv".into(),
    ]);
    log::info!(
        "Launching scrcpy display for '{}' (fps cap={})",
        config.serial,
        config.fps
    );
    log::debug!("scrcpy arguments: {args:?}");
    let mut child = Command::new("scrcpy")
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| {
            log::error!("Could not start scrcpy for '{}': {error}", config.serial);
            format!("Could not start scrcpy: {error}")
        })?;
    log::info!(
        "Started scrcpy for '{}' with pid {}",
        config.serial,
        child.id()
    );
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| "scrcpy produced no video stream".to_string())?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| "scrcpy produced no logs".to_string())?;
    let (read_fd, write_fd) = create_stream_pipe()?;
    let read_file = unsafe { File::from_raw_fd(read_fd) };
    let read_num = read_file.as_raw_fd();
    let failure = Arc::new(Mutex::new(None));
    let feeder_failure = failure.clone();
    let feeder = thread::Builder::new()
        .name("scrcpy-video-feed".into())
        .spawn(move || {
            let mut sink = unsafe { File::from_raw_fd(write_fd) };
            if let Err(error) = io::copy(&mut stdout, &mut sink) {
                let message = format!("scrcpy video stream forwarding failed: {error}");
                log::error!("{message}");
                record_failure(&feeder_failure, message);
            } else {
                log::debug!("scrcpy video stream ended");
            }
        })
        .map_err(|error| {
            log::error!("Could not start scrcpy video forwarding thread: {error}");
            error.to_string()
        })?;
    let serial = config.serial.clone();
    let logger_failure = failure.clone();
    let logger = thread::Builder::new()
        .name("scrcpy-log-drain".into())
        .spawn(move || {
            let mut stderr = io::BufReader::new(stderr);
            let mut line = String::new();
            loop {
                line.clear();
                match stderr.read_line(&mut line) {
                    Ok(0) => break,
                    Ok(_) => {
                        let line = line.trim_end();
                        log::warn!("scrcpy[{serial}]: {line}");
                        if let Some(error) = startup_failure(line) {
                            record_failure(
                                &logger_failure,
                                format!("scrcpy failed for '{serial}': {error}"),
                            );
                        }
                    }
                    Err(error) => {
                        log::error!("Could not read scrcpy[{serial}] stderr: {error}");
                        break;
                    }
                }
            }
        })
        .map_err(|error| {
            log::error!("Could not start scrcpy log thread: {error}");
            error.to_string()
        })?;
    std::mem::forget(read_file);
    Ok(Running {
        serial: config.serial.clone(),
        codec,
        child,
        feeder,
        logger,
        read_fd: read_num,
        failure,
    })
}

pub fn start_native_recording(
    config: &Config,
    path: std::path::PathBuf,
) -> Result<NativeRecording, String> {
    let (mut args, codec) = common_args(config)?;
    args.extend([
        "--no-playback".into(),
        "--no-control".into(),
        "--no-window".into(),
        "--no-audio".into(),
        // Debug verbosity is required for the server's capture-start marker,
        // which anchors native PTS 0 on the session timeline.
        "--verbosity=debug".into(),
        format!("--record={}", path.display()),
        "--record-format=mkv".into(),
    ]);
    log::info!(
        "Starting native scrcpy recording for '{}' using {codec} at '{}'",
        config.serial,
        path.display()
    );
    log::debug!("Native scrcpy recording arguments: {args:?}");
    let process_started = std::time::Instant::now();
    let mut child = Command::new("scrcpy")
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| format!("Could not start native scrcpy recording: {error}"))?;
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let failure = Arc::new(Mutex::new(None));
    let capture_started = Arc::new(Mutex::new(None));
    let mut loggers = Vec::new();
    let streams: [(&str, Option<Box<dyn io::Read + Send>>); 2] = [
        (
            "scrcpy-record-out",
            stdout.map(|out| Box::new(out) as Box<dyn io::Read + Send>),
        ),
        (
            "scrcpy-record-err",
            stderr.map(|err| Box::new(err) as Box<dyn io::Read + Send>),
        ),
    ];
    for (name, stream) in streams {
        let Some(stream) = stream else {
            continue;
        };
        let logger_failure = failure.clone();
        let marker = capture_started.clone();
        let serial = config.serial.clone();
        let spawned = thread::Builder::new()
            .name(name.into())
            .spawn(move || drain_native_log(stream, &serial, &logger_failure, &marker));
        match spawned {
            Ok(handle) => loggers.push(handle),
            Err(error) => {
                let _ = unsafe { libc::kill(child.id() as i32, libc::SIGINT) };
                let _ = child.wait();
                return Err(format!("Could not start native scrcpy log thread: {error}"));
            }
        }
    }
    Ok(NativeRecording {
        child: Some(child),
        loggers,
        path,
        codec,
        failure,
        process_started,
        capture_started,
    })
}

fn drain_native_log(
    stream: Box<dyn io::Read + Send>,
    serial: &str,
    failure: &Mutex<Option<String>>,
    capture_started: &Mutex<Option<std::time::Instant>>,
) {
    let mut reader = io::BufReader::new(stream);
    let mut bytes = Vec::new();
    loop {
        bytes.clear();
        match reader.read_until(b'\n', &mut bytes) {
            Ok(0) => break,
            Ok(_) => {
                let seen = std::time::Instant::now();
                let line = String::from_utf8_lossy(&bytes);
                let line = line.trim_end();
                if is_capture_start_marker(line)
                    && let Ok(mut started) = capture_started.lock()
                    && started.is_none()
                {
                    *started = Some(seen);
                    log::info!("scrcpy-record[{serial}]: capture started ({line})");
                }
                log::debug!("scrcpy-record[{serial}]: {line}");
                if let Some(error) = startup_failure(line) {
                    record_failure(
                        failure,
                        format!("Native scrcpy recording failed for '{serial}': {error}"),
                    );
                }
            }
            Err(error) => {
                log::warn!("Could not read native scrcpy logs for '{serial}': {error}");
                break;
            }
        }
    }
}

fn common_args(config: &Config) -> Result<(Vec<String>, &'static str), String> {
    let codec = select_scrcpy_codec(has_decoder("video/x-h264"), has_decoder("video/x-vp9"))?;
    let mut args = vec!["--serial".to_string(), config.serial.clone()];
    args.push(format!("--video-codec={codec}"));
    args.push("--video-source=display".into());
    args.push(format!("--max-fps={}", config.fps));
    Ok((args, codec))
}

impl NativeRecording {
    pub fn path(&self) -> &std::path::Path {
        &self.path
    }

    pub fn codec(&self) -> &'static str {
        self.codec
    }

    /// Host instant at which the native file's first frame (PTS 0) was captured.
    /// Falls back to process launch when the server marker was not observed;
    /// the caller must label that case as an estimate.
    pub fn capture_start(&self) -> (std::time::Instant, bool) {
        match self
            .capture_started
            .lock()
            .ok()
            .and_then(|started| *started)
        {
            Some(started) => (started, true),
            None => (self.process_started, false),
        }
    }

    pub fn check(&mut self) -> Result<(), String> {
        if let Some(error) = self
            .failure
            .lock()
            .map_err(|_| "Native scrcpy recording status lock was poisoned".to_string())?
            .clone()
        {
            return Err(error);
        }
        let Some(child) = self.child.as_mut() else {
            return Err("Native scrcpy recording is already stopped".into());
        };
        match child.try_wait() {
            Ok(Some(status)) => Err(format!(
                "Native scrcpy recording exited with {status} for '{}'",
                self.path.display()
            )),
            Ok(None) => Ok(()),
            Err(error) => Err(format!("Could not check native scrcpy recorder: {error}")),
        }
    }

    pub fn finish(&mut self) -> Result<(), String> {
        let mut status = None;
        if let Some(mut child) = self.child.take() {
            match child.try_wait() {
                Ok(Some(exited)) => status = Some(exited),
                Ok(None) => {
                    if unsafe { libc::kill(child.id() as i32, libc::SIGINT) } != 0 {
                        log::warn!(
                            "Could not gracefully stop scrcpy recording: {}",
                            io::Error::last_os_error()
                        );
                    }
                }
                Err(error) => log::warn!("Could not check scrcpy recording process: {error}"),
            }
            if status.is_none() {
                status = child.wait().ok();
            }
        }
        for logger in self.loggers.drain(..) {
            if logger.join().is_err() {
                log::error!("Native scrcpy recording log thread panicked");
            }
        }
        if let Some(error) = self
            .failure
            .lock()
            .map_err(|_| "Native scrcpy recording status lock was poisoned".to_string())?
            .clone()
        {
            return Err(error);
        }
        if let Some(status) = status
            && !status.success()
        {
            return Err(format!(
                "Native scrcpy recording exited with {status} for '{}'",
                self.path.display()
            ));
        }
        Ok(())
    }
}

impl Drop for NativeRecording {
    fn drop(&mut self) {
        let _ = self.finish();
    }
}

impl Running {
    pub fn check(&mut self) -> Result<(), String> {
        if let Some(error) = self
            .failure
            .lock()
            .map_err(|_| "scrcpy status lock was poisoned".to_string())?
            .clone()
        {
            return Err(error);
        }
        match self.child.try_wait() {
            Ok(Some(status)) => {
                return Err(format!("scrcpy exited unexpectedly with {status}"));
            }
            Ok(None) => {}
            Err(error) => {
                return Err(format!(
                    "Could not check scrcpy process for '{}': {error}",
                    self.serial
                ));
            }
        }
        if self.feeder.is_finished() {
            return Err("scrcpy video stream stopped unexpectedly".to_string());
        }
        Ok(())
    }
}

pub fn stop(running: Running, source_label: &str) {
    log::debug!("Stopping scrcpy runtime for '{source_label}'");
    let mut child = running.child;
    if let Err(error) = child.kill() {
        log::debug!("Could not kill scrcpy for '{source_label}': {error}");
    }
    match child.wait() {
        Ok(status) => log::info!("scrcpy for '{source_label}' exited with {status}"),
        Err(error) => log::warn!("Could not wait for scrcpy for '{source_label}': {error}"),
    }
    if running.feeder.join().is_err() {
        log::error!("scrcpy video forwarding thread for '{source_label}' panicked");
    }
    if running.logger.join().is_err() {
        log::error!("scrcpy log thread for '{source_label}' panicked");
    }
}

fn record_failure(failure: &Mutex<Option<String>>, error: String) {
    match failure.lock() {
        Ok(mut failure) => *failure = Some(error),
        Err(_) => log::error!(
            "Could not record scrcpy stream failure because its status lock was poisoned"
        ),
    }
}

fn startup_failure(line: &str) -> Option<&'static str> {
    let line = line.to_ascii_lowercase();
    if line.contains("camera_in_use") || line.contains("cameraaccessexception") {
        Some("the phone camera is already in use by another app; close that app and retry")
    } else if line.contains("camera error:") {
        Some("scrcpy could not open the phone camera; it may be in use by another app")
    } else if line.contains("video encoding error") {
        Some("the phone's video encoder failed to start")
    } else {
        None
    }
}

fn has_decoder(media_type: &str) -> bool {
    let factories = match media_type {
        "video/x-h264" => &[
            "avdec_h264",
            "openh264dec",
            "vaapih264dec",
            "vah264dec",
            "nvh264sldec",
            "qsvh264dec",
            "v4l2slh264dec",
        ][..],
        "video/x-vp9" => &["avdec_vp9", "vp9dec", "vaapivp9dec", "vulkanvp9dec"][..],
        _ => &[][..],
    };
    factories
        .iter()
        .any(|name| gst::ElementFactory::find(name).is_some())
}

pub fn has_h264_decoder() -> bool {
    has_decoder("video/x-h264")
}

fn select_scrcpy_codec(h264_available: bool, vp9_available: bool) -> Result<&'static str, String> {
    if h264_available {
        Ok("h264")
    } else if vp9_available {
        log::warn!("No GStreamer H264 decoder is available; using scrcpy VP9 instead");
        Ok("vp9")
    } else {
        Err(
            "GStreamer cannot decode scrcpy video: install an H264 decoder (gstreamer1.0-libav or gstreamer1.0-plugins-bad) or a VP9 decoder"
                .into(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::{select_scrcpy_codec, startup_failure};

    #[test]
    fn preview_uses_real_decoded_scrcpy_frames() {
        let description = super::pipeline_description(42);
        let recording_tee = description.find("tee name=recording_tee").unwrap();
        let convert = description.find("videoconvert").unwrap();
        let rgba = description.find("format=RGBA").unwrap();
        let capture_tee = description.find("tee name=capture_tee").unwrap();
        assert!(recording_tee < convert);
        assert!(convert < capture_tee);
        assert!(convert < rgba);
        assert!(!description.contains("videoscale"));
        assert!(!description.contains("width=480,height=360"));
        assert!(
            description.contains("appsink name=preview_sink max-buffers=1 drop=true sync=true")
        );
        assert!(description.contains("max-size-time=1000000000"));
        assert!(description.contains("identity name=scrcpy_input_rate"));
        assert!(!description.contains("imagefreeze"));
        assert!(!description.contains("leaky=downstream") || description.contains("capture_tee."));
    }

    #[test]
    fn native_capture_start_marker_matches_server_display_creation_only() {
        assert!(super::is_capture_start_marker(
            "[server] DEBUG: Display: using SurfaceControl API"
        ));
        assert!(super::is_capture_start_marker(
            "[server] DEBUG: Display: using DisplayManager API"
        ));
        // Client-side "recording started" is logged before the encoder exists.
        assert!(!super::is_capture_start_marker(
            "INFO: Recording started to matroska file: /tmp/x.mkv"
        ));
        assert!(!super::is_capture_start_marker(
            "[server] DEBUG: Using video encoder: 'OMX.hisi.video.encoder.avc'"
        ));
    }

    #[test]
    fn reports_scrcpy_camera_busy_instead_of_downstream_errors() {
        assert_eq!(
            startup_failure(
                "java.io.IOException: android.hardware.camera2.CameraAccessException: CAMERA_IN_USE"
            ),
            Some("the phone camera is already in use by another app; close that app and retry")
        );
        assert_eq!(
            startup_failure("[server] ERROR: Camera error: 1"),
            Some("scrcpy could not open the phone camera; it may be in use by another app")
        );
        assert_eq!(
            startup_failure("ERROR: Video encoding error"),
            Some("the phone's video encoder failed to start")
        );
        assert_eq!(
            startup_failure("ERROR: Recording failed to /dev/stdout"),
            None
        );
        assert_eq!(startup_failure("1 file pushed"), None);
    }

    #[test]
    fn prefers_h264_when_a_decoder_is_available() {
        assert_eq!(select_scrcpy_codec(true, true).unwrap(), "h264");
        assert_eq!(select_scrcpy_codec(true, false).unwrap(), "h264");
    }

    #[test]
    fn falls_back_to_vp9_only_when_h264_is_unavailable() {
        assert_eq!(select_scrcpy_codec(false, true).unwrap(), "vp9");
        assert!(select_scrcpy_codec(false, false).is_err());
    }
}

fn create_stream_pipe() -> Result<(i32, i32), String> {
    let mut fds = [0; 2];
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return Err(io::Error::last_os_error().to_string());
    }
    Ok((fds[0], fds[1]))
}
