use std::{
    fs::File,
    io::{self, BufRead},
    os::fd::{AsRawFd, FromRawFd},
    process::{Child, Command, Stdio},
    thread::{self, JoinHandle},
};

use crate::sources::SourceKind;

pub struct Config {
    pub serial: String,
    pub id: u32,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub zoom: f64,
    pub torch: bool,
    pub camera: bool,
}

pub struct Running {
    pub child: Child,
    pub feeder: JoinHandle<()>,
    pub logger: JoinHandle<()>,
    pub read_fd: i32,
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
        sources.push(SourceKind::PhoneDisplay {
            serial: serial.to_string(),
            name: format!("{phone_name} · display"),
        });
        if sdk >= 31 {
            let cameras = match probe_phone_cameras(serial) {
                Ok(cameras) => cameras,
                Err(error) => {
                    log::warn!("Could not enumerate scrcpy cameras for '{serial}': {error}");
                    Vec::new()
                }
            };
            sources.push(SourceKind::PhoneCamera {
                serial: serial.to_string(),
                name: format!("{phone_name} · camera"),
                cameras,
            });
        } else {
            sources.push(SourceKind::DroidCam {
                serial: serial.to_string(),
                name: format!("{phone_name} · DroidCam (configure phone app/OBS V4L2)"),
            });
        }
    }
    sources
}

pub fn camera_config(serial: &str, cameras: &[PhoneCamera]) -> Result<Config, String> {
    let camera = cameras
        .first()
        .ok_or_else(|| "No phone cameras enumerated".to_string())?;
    let size = camera
        .sizes
        .iter()
        .filter_map(|size| parse_dimensions(size))
        .filter(|(width, height)| *width <= 1920 && *height <= 1080)
        .max_by_key(|(width, height)| width * height)
        .or_else(|| {
            camera
                .sizes
                .iter()
                .filter_map(|size| parse_dimensions(size))
                .max_by_key(|(width, height)| width * height)
        })
        .ok_or_else(|| "No phone camera sizes".to_string())?;
    Ok(Config {
        serial: serial.to_string(),
        id: camera.id,
        width: size.0,
        height: size.1,
        fps: *camera
            .fps
            .iter()
            .filter(|fps| **fps <= 30)
            .max()
            .unwrap_or(&30),
        zoom: camera.min_zoom,
        torch: false,
        camera: true,
    })
}

pub fn display_config(serial: &str) -> Config {
    Config {
        serial: serial.to_string(),
        id: 0,
        width: 0,
        height: 0,
        fps: 30,
        zoom: 1.0,
        torch: false,
        camera: false,
    }
}

fn parse_dimensions(value: &str) -> Option<(u32, u32)> {
    let (width, height) = value.split_once('x')?;
    Some((width.parse().ok()?, height.parse().ok()?))
}

pub fn pipeline_description(read_fd: i32) -> String {
    format!(
        "fdsrc fd={read_fd} ! matroskademux ! decodebin ! videoconvert ! video/x-raw,format=RGBA ! tee name=capture_tee capture_tee. ! queue leaky=downstream max-size-buffers=1 ! appsink name=preview_sink max-buffers=1 drop=true sync=true"
    )
}

pub fn launch(config: &Config) -> Result<Running, String> {
    let mut args = vec!["--serial".to_string(), config.serial.clone()];
    args.push(if config.camera {
        "--video-source=camera".into()
    } else {
        "--video-source=display".into()
    });
    if config.camera {
        args.extend([
            format!("--camera-id={}", config.id),
            format!("--camera-size={}x{}", config.width, config.height),
            format!("--camera-fps={}", config.fps),
            format!("--camera-zoom={}", config.zoom),
        ]);
        if config.torch {
            args.push("--camera-torch".into());
        }
    }
    args.extend([
        "--no-window".into(),
        "--no-audio".into(),
        "--verbosity=error".into(),
        "--record=/dev/stdout".into(),
        "--record-format=mkv".into(),
    ]);
    log::info!(
        "Launching scrcpy for '{}' (camera={}, id={}, size={}x{}, fps={}, zoom={})",
        config.serial,
        config.camera,
        config.id,
        config.width,
        config.height,
        config.fps,
        config.zoom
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
    let feeder = thread::Builder::new()
        .name("scrcpy-video-feed".into())
        .spawn(move || {
            let mut sink = unsafe { File::from_raw_fd(write_fd) };
            if let Err(error) = io::copy(&mut stdout, &mut sink) {
                log::error!("scrcpy video stream forwarding failed: {error}");
            } else {
                log::debug!("scrcpy video stream ended");
            }
        })
        .map_err(|error| {
            log::error!("Could not start scrcpy video forwarding thread: {error}");
            error.to_string()
        })?;
    let serial = config.serial.clone();
    let logger = thread::Builder::new()
        .name("scrcpy-log-drain".into())
        .spawn(move || {
            let mut stderr = io::BufReader::new(stderr);
            let mut line = String::new();
            loop {
                line.clear();
                match stderr.read_line(&mut line) {
                    Ok(0) => break,
                    Ok(_) => log::warn!("scrcpy[{serial}]: {}", line.trim_end()),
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
        child,
        feeder,
        logger,
        read_fd: read_num,
    })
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

fn create_stream_pipe() -> Result<(i32, i32), String> {
    let mut fds = [0; 2];
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return Err(io::Error::last_os_error().to_string());
    }
    Ok((fds[0], fds[1]))
}

#[derive(Clone, Debug, PartialEq)]
pub struct PhoneCamera {
    pub id: u32,
    pub facing: String,
    pub sensor_size: String,
    pub fps: Vec<u32>,
    pub min_zoom: f64,
    pub max_zoom: f64,
    pub sizes: Vec<String>,
}

pub fn parse_phone_cameras(text: &str) -> Vec<PhoneCamera> {
    let mut cameras: Vec<PhoneCamera> = Vec::new();
    let mut current_camera = None;
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("--camera-id=") {
            let Some((id, details)) = rest.split_once(' ') else {
                continue;
            };
            let Some(id) = id.parse::<u32>().ok() else {
                continue;
            };
            let inside = details.trim().trim_start_matches('(').trim_end_matches(')');
            let (details, zoom_range) = inside
                .split_once(", zoom-range=[")
                .map(|(details, zoom)| (details, Some(zoom.trim_end_matches(']'))))
                .unwrap_or((inside, None));
            let (details, fps) = if let Some((prefix, rest)) = details.split_once("fps={") {
                let rates = rest
                    .split('}')
                    .next()
                    .unwrap_or_default()
                    .split(',')
                    .filter_map(|value| value.trim().parse().ok())
                    .collect();
                (prefix.trim_end_matches(',').trim(), rates)
            } else {
                (details, Vec::new())
            };
            let parts: Vec<_> = details.split(',').map(str::trim).collect();
            let facing = parts.first().copied().unwrap_or("unknown").to_string();
            let sensor_size = parts.get(1).copied().unwrap_or("unknown").to_string();
            let zoom = zoom_range.and_then(|value| value.split_once(", "));
            let (min_zoom, max_zoom) = zoom
                .and_then(|(min, max)| Some((min.parse().ok()?, max.parse().ok()?)))
                .unwrap_or((1.0, 1.0));
            cameras.push(PhoneCamera {
                id,
                facing,
                sensor_size,
                fps,
                min_zoom,
                max_zoom,
                sizes: Vec::new(),
            });
            current_camera = Some(cameras.len() - 1);
            continue;
        }
        if let Some(size) = trimmed
            .strip_prefix("- ")
            .and_then(|value| value.split_whitespace().next())
            && size.contains('x')
            && let Some(index) = current_camera
            && let Some(camera) = cameras.get_mut(index)
            && !camera.sizes.iter().any(|existing| existing == size)
        {
            camera.sizes.push(size.to_string());
        }
    }
    cameras
}

pub fn probe_phone_cameras(serial: &str) -> Result<Vec<PhoneCamera>, String> {
    log::debug!("Probing scrcpy camera capabilities for Android device '{serial}'");
    let output = Command::new("scrcpy")
        .args(["--serial", serial, "--list-camera-sizes"])
        .output()
        .map_err(|error| format!("Could not run scrcpy: {error}"))?;
    if !output.status.success() {
        log::warn!(
            "scrcpy camera probe failed for '{serial}' ({}): {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        );
        return Err(String::from_utf8_lossy(&output.stderr).trim().to_string());
    }
    let text = format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let cameras = parse_phone_cameras(&text);
    if cameras.is_empty() {
        Err("scrcpy did not report any phone cameras".into())
    } else {
        log::info!(
            "Found {} scrcpy camera(s) for Android device '{serial}'",
            cameras.len()
        );
        Ok(cameras)
    }
}
