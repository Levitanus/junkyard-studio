use std::{
    io::{self, Read, Write},
    net::{Shutdown, SocketAddr, TcpStream},
    path::PathBuf,
    process::Command,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use gstreamer_app::AppSrc;

const PACKAGE: &str = "com.junkyard.studio.companion";
const DEVICE_PORT: &str = "27643";
const MAGIC: &[u8; 8] = b"VRCAM001";
const PROTOCOL_VERSION: u16 = 1;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const STREAM_READ_TIMEOUT: Duration = Duration::from_secs(10);
const STARTUP_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_DIMENSION: u16 = 8192;
const MAX_FRAME_BYTES: usize = 64 * 1024 * 1024;

pub const MIN_SDK: u32 = 26;

pub struct Stream {
    serial: String,
    forward: AdbForward,
    socket: TcpStream,
    initial_packets: Vec<Packet>,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub controls: CameraControls,
    control_socket: Option<TcpStream>,
}

/// Manual camera controls reported by the companion app.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CameraControls {
    pub iso: Option<(i64, i64)>,
    pub exposure: Option<(i64, i64)>,
    pub ev: Option<(i64, i64, f64)>,
    pub focus: Option<(f64, f64)>,
    pub zoom: Option<(f64, f64)>,
    pub awb_modes: Vec<String>,
    pub af_modes: Vec<String>,
    pub scene_modes: Vec<String>,
    pub effect_modes: Vec<String>,
    pub torch: bool,
}

impl CameraControls {
    pub fn is_empty(&self) -> bool {
        self.iso.is_none()
            && self.exposure.is_none()
            && self.ev.is_none()
            && self.focus.is_none()
            && self.zoom.is_none()
            && self.awb_modes.is_empty()
            && self.af_modes.is_empty()
            && self.scene_modes.is_empty()
            && self.effect_modes.is_empty()
            && !self.torch
    }
}

fn parse_capabilities(text: &str) -> CameraControls {
    let mut controls = CameraControls::default();
    for line in text.lines() {
        let mut parts = line.split_whitespace();
        let key = parts.next().unwrap_or_default();
        let values: Vec<&str> = parts.collect();
        match key {
            "iso" if values.len() >= 2 => {
                controls.iso = Some((
                    values[0].parse().unwrap_or(0),
                    values[1].parse().unwrap_or(0),
                ));
            }
            "exposure" if values.len() >= 2 => {
                controls.exposure = Some((
                    values[0].parse().unwrap_or(0),
                    values[1].parse().unwrap_or(0),
                ));
            }
            "ev" if values.len() >= 3 => {
                controls.ev = Some((
                    values[0].parse().unwrap_or(0),
                    values[1].parse().unwrap_or(0),
                    values[2].parse().unwrap_or(1.0),
                ));
            }
            "focus" if !values.is_empty() => {
                let max: f64 = values[0].parse().unwrap_or(0.0);
                if max > 0.0 {
                    controls.focus = Some((0.0, max));
                }
            }
            "zoom" if !values.is_empty() => {
                let max: f64 = values[0].parse().unwrap_or(1.0);
                if max > 1.0 {
                    controls.zoom = Some((1.0, max));
                }
            }
            "awb" => controls.awb_modes = split_modes(values.first().copied()),
            "af" => controls.af_modes = split_modes(values.first().copied()),
            "scene" => controls.scene_modes = split_modes(values.first().copied()),
            "effect" => controls.effect_modes = split_modes(values.first().copied()),
            "flash" => controls.torch = values.first() == Some(&"1"),
            _ => {}
        }
    }
    controls
}

fn split_modes(value: Option<&str>) -> Vec<String> {
    value
        .unwrap_or("none")
        .split(',')
        .filter(|mode| !mode.is_empty() && *mode != "none")
        .map(str::to_string)
        .collect()
}

pub struct Running {
    serial: String,
    forward: AdbForward,
    shutdown_socket: TcpStream,
    stop: Arc<AtomicBool>,
    worker: JoinHandle<()>,
    failure: Arc<Mutex<Option<String>>>,
    control_socket: Mutex<Option<TcpStream>>,
}

struct AdbForward {
    serial: String,
    local_port: u16,
    active: bool,
}

#[derive(Debug)]
struct Handshake {
    width: u32,
    height: u32,
    fps: u32,
}

enum Packet {
    CodecConfig(Vec<u8>),
    Frame {
        pts_ns: u64,
        keyframe: bool,
        data: Vec<u8>,
    },
    EndOfStream,
    ControlReply(String),
}

pub fn connect(serial: &str) -> Result<Stream, String> {
    ensure_installed(serial)?;
    let mut forward = AdbForward::create(serial)?;
    let result = (|| {
        launch_app(serial)?;
        let address = SocketAddr::from(([127, 0, 0, 1], forward.local_port));
        let deadline = Instant::now() + STARTUP_TIMEOUT;
        let mut socket = loop {
            match TcpStream::connect_timeout(&address, Duration::from_millis(300)) {
                Ok(socket) => break socket,
                Err(error) if Instant::now() < deadline => {
                    log::debug!("Waiting for Android camera service on '{serial}': {error}");
                    thread::sleep(Duration::from_millis(250));
                }
                Err(error) => {
                    return Err(format!(
                        "Could not connect to the Android camera app on '{serial}': {error}. Open the companion app, grant camera permission, and retry."
                    ));
                }
            }
        };
        socket
            .set_read_timeout(Some(CONNECT_TIMEOUT))
            .map_err(|error| format!("Could not configure Android camera socket: {error}"))?;
        let handshake = read_handshake(&mut socket)?;
        socket
            .set_read_timeout(Some(STREAM_READ_TIMEOUT))
            .map_err(|error| format!("Could not configure Android camera stream: {error}"))?;
        let (controls, initial_packets) = read_capabilities(&mut socket);
        log::info!(
            "Connected to local Android camera app on '{serial}' at {}x{}@{}",
            handshake.width,
            handshake.height,
            handshake.fps
        );
        let control_socket = socket.try_clone().ok();
        Ok((socket, handshake, controls, control_socket, initial_packets))
    })();

    match result {
        Ok((socket, handshake, controls, control_socket, initial_packets)) => Ok(Stream {
            serial: serial.to_string(),
            forward,
            socket,
            initial_packets,
            width: handshake.width,
            height: handshake.height,
            fps: handshake.fps,
            controls,
            control_socket,
        }),
        Err(error) => {
            forward.remove();
            Err(error)
        }
    }
}

fn read_capabilities(socket: &mut TcpStream) -> (CameraControls, Vec<Packet>) {
    let previous = socket
        .read_timeout()
        .ok()
        .flatten()
        .unwrap_or(STREAM_READ_TIMEOUT);
    let _ = socket.set_read_timeout(Some(Duration::from_millis(1_500)));
    let mut controls = CameraControls::default();
    let mut initial_packets = Vec::new();
    loop {
        match read_packet(socket) {
            Ok(Packet::ControlReply(text)) => {
                controls = parse_capabilities(&text);
                break;
            }
            Ok(packet @ Packet::CodecConfig(_)) => initial_packets.push(packet),
            Ok(packet @ Packet::Frame { .. }) => {
                initial_packets.push(packet);
                break;
            }
            Ok(Packet::EndOfStream) => {
                initial_packets.push(Packet::EndOfStream);
                break;
            }
            Err(error) => {
                log::debug!("Stopped waiting for Android camera capabilities: {error}");
                break;
            }
        }
    }
    let _ = socket.set_read_timeout(Some(previous));
    if controls.is_empty() {
        log::debug!("Android camera app did not report manual camera controls");
    } else {
        log::debug!("Android camera app reported manual controls: {controls:?}");
    }
    (controls, initial_packets)
}

/// Send a camera control command to the companion app.
pub fn send_control(running: &Running, command: &str) {
    running.send_control(command);
}

impl Stream {
    pub fn start(self, appsrc: AppSrc) -> Result<Running, String> {
        let shutdown_socket = self.socket.try_clone().map_err(|error| {
            format!("Could not prepare Android camera stream shutdown: {error}")
        })?;
        let serial = self.serial.clone();
        let worker_serial = serial.clone();
        let fps = self.fps;
        let stop = Arc::new(AtomicBool::new(false));
        let worker_stop = stop.clone();
        let failure = Arc::new(Mutex::new(None));
        let worker_failure = failure.clone();
        let initial_packets = self.initial_packets;
        let worker = thread::Builder::new()
            .name(format!("phonecam-stream-{}", thread_name(&serial)))
            .spawn(move || {
                let mut socket = self.socket;
                let mut initial_packets = initial_packets.into_iter();
                let mut stream_start_pts = None;
                let mut frame_count = 0_u64;
                loop {
                    if worker_stop.load(Ordering::Relaxed) {
                        break;
                    }
                    let packet = match initial_packets
                        .next()
                        .map(Ok)
                        .unwrap_or_else(|| read_packet(&mut socket))
                    {
                        Ok(packet) => packet,
                        Err(_error) if worker_stop.load(Ordering::Relaxed) => break,
                        Err(error) => {
                            record_failure(
                                &worker_failure,
                                format!("Android camera stream for '{worker_serial}' failed: {error}"),
                            );
                            break;
                        }
                    };
                    let (data, pts_ns, is_config, keyframe) = match packet {
                        Packet::CodecConfig(data) => {
                            log::info!("Received H.264 codec configuration from Android camera '{worker_serial}' ({} bytes)", data.len());
                            (data, None, true, false)
                        }
                        Packet::Frame {
                            pts_ns,
                            keyframe,
                            data,
                        } => {
                            frame_count += 1;
                            if frame_count == 1 || frame_count % 300 == 0 {
                                log::info!("Received Android camera frame {frame_count} from '{worker_serial}' ({} bytes, keyframe={keyframe})", data.len());
                            }
                            let start = *stream_start_pts.get_or_insert(pts_ns);
                            (data, Some(pts_ns.saturating_sub(start)), false, keyframe)
                        }
                        Packet::ControlReply(_) => continue,
                        Packet::EndOfStream => break,
                    };
                    let mut buffer = gstreamer::Buffer::from_mut_slice(data);
                    if let Some(buffer) = buffer.get_mut() {
                        if let Some(pts_ns) = pts_ns {
                            buffer.set_pts(gstreamer::ClockTime::from_nseconds(pts_ns));
                            buffer.set_dts(gstreamer::ClockTime::from_nseconds(pts_ns));
                            buffer.set_duration(gstreamer::ClockTime::from_nseconds(
                                1_000_000_000 / u64::from(fps),
                            ));
                        } else {
                            buffer.set_flags(gstreamer::BufferFlags::HEADER);
                        }
                        if !is_config && !keyframe {
                            buffer.set_flags(gstreamer::BufferFlags::DELTA_UNIT);
                        }
                    }
                    if let Err(error) = appsrc.push_buffer(buffer) {
                        if !worker_stop.load(Ordering::Relaxed) {
                            record_failure(
                                &worker_failure,
                                format!("Could not push Android camera frame from '{worker_serial}': {error}"),
                            );
                        }
                        break;
                    }
                }
                if let Err(error) = appsrc.end_of_stream()
                    && !worker_stop.load(Ordering::Relaxed)
                {
                    log::warn!(
                        "Could not end Android camera stream for '{worker_serial}': {error}"
                    );
                }
            })
            .map_err(|error| format!("Could not start Android camera stream reader: {error}"))?;

        log::info!("Started local Android camera stream for '{serial}'");
        Ok(Running {
            serial,
            forward: self.forward,
            shutdown_socket,
            stop,
            worker,
            failure,
            control_socket: Mutex::new(self.control_socket),
        })
    }
}

impl Running {
    fn send_control(&self, command: &str) {
        let guard = match self.control_socket.lock() {
            Ok(guard) => guard,
            Err(_) => {
                log::warn!(
                    "Android camera control lock was poisoned for '{}'",
                    self.serial
                );
                return;
            }
        };
        let Some(socket) = guard.as_ref() else {
            return;
        };
        let mut socket = match socket.try_clone() {
            Ok(socket) => socket,
            Err(error) => {
                log::warn!("Could not clone Android camera control socket: {error}");
                return;
            }
        };
        let payload = command.as_bytes();
        let length = u32::try_from(payload.len()).unwrap_or(0);
        let frame = {
            let mut frame = Vec::with_capacity(4 + payload.len());
            frame.extend_from_slice(&length.to_be_bytes());
            frame.extend_from_slice(payload);
            frame
        };
        if let Err(error) = socket.write_all(&frame).and_then(|()| socket.flush()) {
            log::warn!(
                "Could not send camera control '{command}' to '{}': {error}",
                self.serial
            );
        } else {
            log::debug!("Sent camera control '{command}' to '{}'", self.serial);
        }
    }
}

impl Running {
    pub fn check(&self) -> Result<(), String> {
        if let Some(error) = self
            .failure
            .lock()
            .map_err(|_| "Android camera stream status lock was poisoned".to_string())?
            .as_ref()
        {
            return Err(error.clone());
        }
        if self.worker.is_finished() {
            return Err(format!(
                "Android camera stream for '{}' stopped unexpectedly",
                self.serial
            ));
        }
        Ok(())
    }
}

pub fn stop(mut running: Running, source_label: &str) {
    running.stop.store(true, Ordering::Relaxed);
    if let Err(error) = running.shutdown_socket.shutdown(Shutdown::Both)
        && error.kind() != io::ErrorKind::NotConnected
    {
        log::debug!("Could not close Android camera socket for '{source_label}': {error}");
    }
    if running.worker.join().is_err() {
        log::error!("Android camera stream reader for '{source_label}' panicked");
    }
    running.forward.remove();
    log::info!("Stopped local Android camera stream for '{source_label}'");
}

fn read_handshake(reader: &mut impl Read) -> Result<Handshake, String> {
    let mut header = [0; 16];
    reader
        .read_exact(&mut header)
        .map_err(|error| format!("Could not read Android camera stream header: {error}"))?;
    if &header[..8] != MAGIC {
        return Err("Android camera app sent an invalid stream magic value".into());
    }
    let version = u16::from_be_bytes([header[8], header[9]]);
    if version != PROTOCOL_VERSION {
        return Err(format!(
            "Android camera app uses unsupported stream protocol version {version}"
        ));
    }
    let width = u16::from_be_bytes([header[10], header[11]]);
    let height = u16::from_be_bytes([header[12], header[13]]);
    let fps = u16::from_be_bytes([header[14], header[15]]);
    if width == 0 || height == 0 || width > MAX_DIMENSION || height > MAX_DIMENSION {
        return Err(format!(
            "Android camera app sent invalid dimensions {width}x{height}"
        ));
    }
    if fps == 0 || fps > 120 {
        return Err(format!("Android camera app sent invalid frame rate {fps}"));
    }
    Ok(Handshake {
        width: u32::from(width),
        height: u32::from(height),
        fps: u32::from(fps),
    })
}

fn read_packet(reader: &mut impl Read) -> Result<Packet, String> {
    let mut header = [0; 16];
    reader
        .read_exact(&mut header)
        .map_err(|error| format!("Could not read Android camera packet header: {error}"))?;
    let packet_type = header[0];
    let flags = header[1];
    let reserved = u16::from_be_bytes([header[2], header[3]]);
    let pts_ns = u64::from_be_bytes(header[4..12].try_into().expect("fixed-size timestamp"));
    let length = u32::from_be_bytes(header[12..16].try_into().expect("fixed-size length")) as usize;
    if reserved != 0 || flags & !1 != 0 {
        return Err("Android camera packet contains unsupported flags".into());
    }
    if length > MAX_FRAME_BYTES {
        return Err(format!(
            "Invalid Android camera packet length {length} (maximum {MAX_FRAME_BYTES})"
        ));
    }
    match packet_type {
        0 | 1 if length > 0 => {
            let mut data = vec![0; length];
            reader.read_exact(&mut data).map_err(|error| {
                format!("Could not read {length}-byte Android camera packet: {error}")
            })?;
            if packet_type == 0 {
                if flags != 0 {
                    return Err("Android camera codec configuration has unsupported flags".into());
                }
                Ok(Packet::CodecConfig(data))
            } else {
                Ok(Packet::Frame {
                    pts_ns,
                    keyframe: flags & 1 != 0,
                    data,
                })
            }
        }
        2 if length == 0 && flags == 0 => Ok(Packet::EndOfStream),
        // Type 3 is a desktop-to-phone control command; type 4 is the
        // phone-to-desktop control reply (capabilities text).
        4 if length > 0 && flags == 0 => {
            let mut data = vec![0; length];
            reader.read_exact(&mut data).map_err(|error| {
                format!("Could not read {length}-byte Android camera packet: {error}")
            })?;
            Ok(Packet::ControlReply(
                String::from_utf8_lossy(&data).into_owned(),
            ))
        }
        0 | 1 => Err("Android camera packet has an empty payload".into()),
        2 => Err("Android camera end-of-stream packet is malformed".into()),
        4 => Err("Android camera control reply has an empty payload".into()),
        _ => Err(format!(
            "Android camera app sent unknown packet type {packet_type}"
        )),
    }
}

fn ensure_installed(serial: &str) -> Result<(), String> {
    let output = Command::new("adb")
        .args(["-s", serial, "shell", "pm", "path", PACKAGE])
        .output()
        .map_err(|error| format!("Could not check Android camera app on '{serial}': {error}"))?;
    if output.status.success() && String::from_utf8_lossy(&output.stdout).contains("package:") {
        return Ok(());
    }
    if !output.status.success() && output.status.code() != Some(1) {
        return Err(format!(
            "Could not check Android camera app on '{serial}' ({}): {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }

    let apk = companion_apk_path();
    if !apk.is_file() {
        return Err(format!(
            "The local Android camera app is not installed on '{serial}' and its APK was not found at '{}'. Put junkyard-studio-companion.apk beside the Junkyard Studio executable or set ANDROID_APP_APK.",
            apk.display()
        ));
    }
    let output = Command::new("adb")
        .args(["-s", serial, "install", "-r"])
        .arg(&apk)
        .output()
        .map_err(|error| format!("Could not install Android camera app on '{serial}': {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "Could not install Android camera app on '{serial}' ({}): {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    log::info!("Installed local Android camera app on '{serial}'");
    Ok(())
}

fn companion_apk_path() -> PathBuf {
    if let Some(path) = std::env::var_os("ANDROID_APP_APK") {
        return PathBuf::from(path);
    }
    std::env::current_exe()
        .ok()
        .and_then(|executable| executable.parent().map(PathBuf::from))
        .unwrap_or_default()
        .join("junkyard-studio-companion.apk")
}

fn launch_app(serial: &str) -> Result<(), String> {
    let component = format!("{PACKAGE}/.MainActivity");
    let output = Command::new("adb")
        .args([
            "-s",
            serial,
            "shell",
            "am",
            "start",
            "-n",
            &component,
            "--ez",
            "start_stream",
            "true",
        ])
        .output()
        .map_err(|error| format!("Could not launch Android camera app on '{serial}': {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "Could not launch Android camera app on '{serial}' ({}): {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(())
}

fn thread_name(serial: &str) -> String {
    serial.replace([':', '/', ' '], "-")
}

fn record_failure(failure: &Mutex<Option<String>>, error: String) {
    match failure.lock() {
        Ok(mut failure) => *failure = Some(error),
        Err(_) => log::error!(
            "Could not record Android camera stream failure because its status lock was poisoned"
        ),
    }
}

impl AdbForward {
    fn create(serial: &str) -> Result<Self, String> {
        let output = Command::new("adb")
            .args([
                "-s",
                serial,
                "forward",
                "tcp:0",
                &format!("tcp:{DEVICE_PORT}"),
            ])
            .output()
            .map_err(|error| {
                format!("Could not create ADB camera forward for '{serial}': {error}")
            })?;
        if !output.status.success() {
            return Err(format!(
                "Could not create ADB camera forward for '{serial}' ({}): {}",
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            ));
        }
        let local_port = String::from_utf8_lossy(&output.stdout)
            .trim()
            .parse::<u16>()
            .map_err(|error| {
                format!(
                    "ADB returned an invalid camera forwarded port for '{serial}': {} ({error})",
                    String::from_utf8_lossy(&output.stdout).trim()
                )
            })?;
        if local_port == 0 {
            return Err(format!(
                "ADB returned port 0 for the Android camera forward on '{serial}'"
            ));
        }
        log::debug!(
            "Forwarded Android camera TCP port {DEVICE_PORT} for '{serial}' to local port {local_port}"
        );
        Ok(Self {
            serial: serial.to_string(),
            local_port,
            active: true,
        })
    }

    fn remove(&mut self) {
        if !self.active {
            return;
        }
        self.active = false;
        let port = format!("tcp:{}", self.local_port);
        match Command::new("adb")
            .args(["-s", &self.serial, "forward", "--remove", &port])
            .output()
        {
            Ok(output) if output.status.success() => {
                log::debug!(
                    "Removed Android camera ADB forward on local port {}",
                    self.local_port
                )
            }
            Ok(output) => log::warn!(
                "Could not remove Android camera ADB forward on local port {} ({}): {}",
                self.local_port,
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            ),
            Err(error) => log::error!(
                "Could not run adb to remove Android camera forward on local port {}: {error}",
                self.local_port
            ),
        }
    }
}

impl Drop for AdbForward {
    fn drop(&mut self) {
        self.remove();
    }
}

#[cfg(test)]
mod tests {
    use std::{
        io::{Cursor, Write},
        net::TcpListener,
    };

    use super::{
        CameraControls, Packet, parse_capabilities, read_capabilities, read_handshake, read_packet,
    };

    fn packet_header(packet_type: u8, flags: u8, pts_ns: u64, length: u32) -> Vec<u8> {
        let mut packet = vec![packet_type, flags];
        packet.extend_from_slice(&0_u16.to_be_bytes());
        packet.extend_from_slice(&pts_ns.to_be_bytes());
        packet.extend_from_slice(&length.to_be_bytes());
        packet
    }

    #[test]
    fn parses_camera_capabilities() {
        let caps = "v2\niso 100 6400\nexposure 100000 800000000\nev -6 6 0.5\n\
                     focus 10.0\nzoom 4.0\nwb 1 4 4 1\n\
                     awb auto,daylight,cloudy\naf off,continuous\n\
                     scene disabled,night\neffect off,mono\nflash 1\n";
        let controls = parse_capabilities(caps);
        assert_eq!(controls.iso, Some((100, 6400)));
        assert_eq!(controls.exposure, Some((100_000, 800_000_000)));
        assert_eq!(controls.ev, Some((-6, 6, 0.5)));
        assert_eq!(controls.focus, Some((0.0, 10.0)));
        assert_eq!(controls.zoom, Some((1.0, 4.0)));
        assert_eq!(controls.awb_modes, ["auto", "daylight", "cloudy"]);
        assert_eq!(controls.af_modes, ["off", "continuous"]);
        assert_eq!(controls.scene_modes, ["disabled", "night"]);
        assert_eq!(controls.effect_modes, ["off", "mono"]);
        assert!(controls.torch);
    }

    #[test]
    fn empty_capabilities_are_reported_as_unavailable() {
        let controls = CameraControls::default();
        assert!(controls.is_empty());
        assert!(parse_capabilities("v2\n").is_empty());
    }

    #[test]
    fn parses_versioned_stream_header() {
        let mut bytes = b"VRCAM001".to_vec();
        bytes.extend_from_slice(&1_u16.to_be_bytes());
        bytes.extend_from_slice(&1280_u16.to_be_bytes());
        bytes.extend_from_slice(&720_u16.to_be_bytes());
        bytes.extend_from_slice(&30_u16.to_be_bytes());
        let mut header = Cursor::new(bytes);
        let handshake = read_handshake(&mut header).unwrap();
        assert_eq!(
            (handshake.width, handshake.height, handshake.fps),
            (1280, 720, 30)
        );
    }

    #[test]
    fn rejects_invalid_stream_header() {
        let error = read_handshake(&mut Cursor::new([0; 16])).unwrap_err();
        assert!(error.contains("magic"));
        let mut bytes = b"VRCAM001".to_vec();
        bytes.extend_from_slice(&1_u16.to_be_bytes());
        bytes.extend_from_slice(&0_u16.to_be_bytes());
        bytes.extend_from_slice(&720_u16.to_be_bytes());
        bytes.extend_from_slice(&30_u16.to_be_bytes());
        let mut header = Cursor::new(bytes);
        assert!(read_handshake(&mut header).is_err());
    }

    #[test]
    fn reads_config_frames_and_end_of_stream_packets() {
        let mut packet = packet_header(0, 0, 0, 2);
        packet.extend_from_slice(&[0x00, 0x00]);
        assert!(matches!(
            read_packet(&mut Cursor::new(packet)).unwrap(),
            Packet::CodecConfig(data) if data == [0x00, 0x00]
        ));

        let mut packet = packet_header(1, 1, 123, 1);
        packet.push(0x65);
        assert!(matches!(
            read_packet(&mut Cursor::new(packet)).unwrap(),
            Packet::Frame { pts_ns: 123, keyframe: true, data } if data == [0x65]
        ));

        let packet = packet_header(2, 0, 0, 0);
        assert!(matches!(
            read_packet(&mut Cursor::new(packet)).unwrap(),
            Packet::EndOfStream
        ));
    }

    #[test]
    fn preserves_codec_config_received_before_capabilities() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let address = listener.local_addr().unwrap();
        let sender = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let mut config = packet_header(0, 0, 0, 2);
            config.extend_from_slice(&[0x12, 0x34]);
            socket.write_all(&config).unwrap();
            let caps = b"iso 100 6400\n";
            let mut reply = packet_header(4, 0, 0, caps.len() as u32);
            reply.extend_from_slice(caps);
            socket.write_all(&reply).unwrap();
        });
        let mut socket = std::net::TcpStream::connect(address).unwrap();
        let (controls, initial_packets) = read_capabilities(&mut socket);
        sender.join().unwrap();

        assert_eq!(controls.iso, Some((100, 6400)));
        assert!(matches!(
            initial_packets.as_slice(),
            [Packet::CodecConfig(data)] if data.as_slice() == [0x12, 0x34]
        ));
    }

    #[test]
    fn rejects_malformed_stream_packets() {
        let packet = packet_header(3, 0, 0, 0);
        assert!(read_packet(&mut Cursor::new(packet)).is_err());
        let packet = packet_header(1, 0, 0, u32::MAX);
        assert!(read_packet(&mut Cursor::new(packet)).is_err());
    }
}
