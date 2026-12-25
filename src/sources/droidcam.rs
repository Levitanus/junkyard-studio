use std::{
    io::{self, Read, Write},
    net::{Shutdown, SocketAddr, TcpStream},
    process::Command,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

use gstreamer_app::AppSrc;

const DROIDCAM_PORT: &str = "4747";
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const STREAM_READ_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_DIMENSION: u32 = 8192;
const MAX_FRAME_BYTES: usize = 64 * 1024 * 1024;

pub struct Stream {
    serial: String,
    forward: AdbForward,
    socket: TcpStream,
    pub width: u32,
    pub height: u32,
}

pub struct Running {
    serial: String,
    forward: AdbForward,
    shutdown_socket: TcpStream,
    stop: Arc<AtomicBool>,
    worker: JoinHandle<()>,
    failure: Arc<Mutex<Option<String>>>,
}

struct AdbForward {
    serial: String,
    local_port: u16,
    active: bool,
}

pub fn connect(serial: &str, width: u32, height: u32) -> Result<Stream, String> {
    validate_dimensions(width, height)?;
    let mut forward = AdbForward::create(serial)?;
    let result = (|| {
        let address = SocketAddr::from(([127, 0, 0, 1], forward.local_port));
        let mut socket =
            TcpStream::connect_timeout(&address, CONNECT_TIMEOUT).map_err(|error| {
                format!("Could not connect to DroidCam on the forwarded port: {error}")
            })?;
        socket
            .set_read_timeout(Some(CONNECT_TIMEOUT))
            .map_err(|error| format!("Could not configure DroidCam socket: {error}"))?;
        let request = video_request(width, height);
        socket
            .write_all(request.as_bytes())
            .map_err(|error| format!("Could not request DroidCam video: {error}"))?;

        let mut header = [0; 9];
        socket
            .read_exact(&mut header)
            .map_err(|error| format!("Could not read DroidCam video header: {error}"))?;
        let (actual_width, actual_height) = parse_video_header(&header)?;
        socket
            .set_read_timeout(Some(STREAM_READ_TIMEOUT))
            .map_err(|error| format!("Could not configure DroidCam video stream: {error}"))?;
        log::info!("Connected to DroidCam on '{serial}' at {actual_width}x{actual_height}");
        Ok((socket, actual_width, actual_height))
    })();

    match result {
        Ok((socket, width, height)) => Ok(Stream {
            serial: serial.to_string(),
            forward,
            socket,
            width,
            height,
        }),
        Err(error) => {
            forward.remove();
            Err(error)
        }
    }
}

impl Stream {
    pub fn start(self, appsrc: AppSrc) -> Result<Running, String> {
        let shutdown_socket = self
            .socket
            .try_clone()
            .map_err(|error| format!("Could not prepare DroidCam stream shutdown: {error}"))?;
        let serial = self.serial.clone();
        let worker_serial = serial.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let worker_stop = stop.clone();
        let failure = Arc::new(Mutex::new(None));
        let worker_failure = failure.clone();
        let worker = thread::Builder::new()
            .name(format!("droidcam-stream-{}", thread_name(&serial)))
            .spawn(move || {
                let mut socket = self.socket;
                loop {
                    if worker_stop.load(Ordering::Relaxed) {
                        break;
                    }
                    let frame = match read_jpeg_frame(&mut socket) {
                        Ok(frame) => frame,
                        Err(_error) if worker_stop.load(Ordering::Relaxed) => break,
                        Err(error) => {
                            record_failure(
                                &worker_failure,
                                format!(
                                    "DroidCam video stream for '{worker_serial}' failed: {error}"
                                ),
                            );
                            break;
                        }
                    };
                    let buffer = gstreamer::Buffer::from_mut_slice(frame);
                    if let Err(error) = appsrc.push_buffer(buffer) {
                        if !worker_stop.load(Ordering::Relaxed) {
                            record_failure(
                                &worker_failure,
                                format!(
                                    "Could not push DroidCam frame from '{worker_serial}': {error}"
                                ),
                            );
                        }
                        break;
                    }
                }
                if let Err(error) = appsrc.end_of_stream()
                    && !worker_stop.load(Ordering::Relaxed)
                {
                    log::warn!("Could not end DroidCam stream for '{worker_serial}': {error}");
                }
            })
            .map_err(|error| format!("Could not start DroidCam stream reader: {error}"))?;

        log::info!("Started direct DroidCam JPEG stream for Android device '{serial}'");
        Ok(Running {
            serial,
            forward: self.forward,
            shutdown_socket,
            stop,
            worker,
            failure,
        })
    }
}

impl Running {
    pub fn check(&self) -> Result<(), String> {
        if let Some(error) = self
            .failure
            .lock()
            .map_err(|_| "DroidCam stream status lock was poisoned".to_string())?
            .as_ref()
        {
            return Err(error.clone());
        }
        if self.worker.is_finished() {
            return Err(format!(
                "DroidCam video stream for '{}' stopped unexpectedly",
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
        log::debug!("Could not close DroidCam socket for '{source_label}': {error}");
    }
    if running.worker.join().is_err() {
        log::error!("DroidCam stream reader for '{source_label}' panicked");
    }
    running.forward.remove();
    log::info!("Stopped direct DroidCam JPEG stream for '{source_label}'");
}

fn record_failure(failure: &Mutex<Option<String>>, error: String) {
    match failure.lock() {
        Ok(mut failure) => *failure = Some(error),
        Err(_) => log::error!(
            "Could not record DroidCam stream failure because its status lock was poisoned"
        ),
    }
}

fn thread_name(serial: &str) -> String {
    serial.replace([':', '/', ' '], "-")
}

fn video_request(width: u32, height: u32) -> String {
    format!("CMD /v2/video.4?{width}x{height}")
}

fn validate_dimensions(width: u32, height: u32) -> Result<(), String> {
    if width == 0 || height == 0 || width > MAX_DIMENSION || height > MAX_DIMENSION {
        return Err(format!(
            "Invalid DroidCam resolution {width}x{height}; dimensions must be between 1 and {MAX_DIMENSION}"
        ));
    }
    Ok(())
}

fn parse_video_header(header: &[u8; 9]) -> Result<(u32, u32), String> {
    if header.starts_with(b"HTTP/") {
        let response_start = String::from_utf8_lossy(header);
        return Err(format!(
            "DroidCam video endpoint returned an HTTP response instead of its binary video header: '{}'. Verify that the DroidCam app is actively serving video on port {DROIDCAM_PORT}",
            response_start.trim_end_matches(char::from(0))
        ));
    }
    let width = u16::from_be_bytes([header[0], header[1]]) as u32;
    let height = u16::from_be_bytes([header[2], header[3]]) as u32;
    validate_dimensions(width, height)?;
    Ok((width, height))
}

fn read_jpeg_frame(reader: &mut impl Read) -> Result<Vec<u8>, String> {
    let mut prefix = [0; 4];
    reader
        .read_exact(&mut prefix)
        .map_err(|error| format!("Could not read DroidCam frame length: {error}"))?;
    let length = u32::from_le_bytes(prefix) as usize;
    if length == 0 || length > MAX_FRAME_BYTES {
        return Err(format!(
            "Invalid DroidCam JPEG frame length {length} (maximum {MAX_FRAME_BYTES})"
        ));
    }
    let mut frame = vec![0; length];
    reader
        .read_exact(&mut frame)
        .map_err(|error| format!("Could not read {length}-byte DroidCam JPEG frame: {error}"))?;
    Ok(frame)
}

impl AdbForward {
    fn create(serial: &str) -> Result<Self, String> {
        let output = Command::new("adb")
            .args([
                "-s",
                serial,
                "forward",
                "tcp:0",
                &format!("tcp:{DROIDCAM_PORT}"),
            ])
            .output()
            .map_err(|error| {
                format!("Could not create ADB port forward for '{serial}': {error}")
            })?;
        if !output.status.success() {
            return Err(format!(
                "Could not create ADB port forward for '{serial}' ({}): {}",
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            ));
        }
        let local_port = String::from_utf8_lossy(&output.stdout)
            .trim()
            .parse::<u16>()
            .map_err(|error| {
                format!(
                    "ADB returned an invalid forwarded port for '{serial}': {} ({error})",
                    String::from_utf8_lossy(&output.stdout).trim()
                )
            })?;
        if local_port == 0 {
            return Err(format!(
                "ADB returned port 0 for the DroidCam forward on '{serial}'"
            ));
        }
        log::debug!(
            "Forwarded DroidCam TCP port {DROIDCAM_PORT} for '{serial}' to local port {local_port}"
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
                    "Removed DroidCam ADB forward on local port {}",
                    self.local_port
                )
            }
            Ok(output) => log::warn!(
                "Could not remove DroidCam ADB forward on local port {} ({}): {}",
                self.local_port,
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            ),
            Err(error) => log::error!(
                "Could not run adb to remove DroidCam forward on local port {}: {error}",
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
    use std::io::Cursor;

    use super::{parse_video_header, read_jpeg_frame, validate_dimensions, video_request};

    #[test]
    fn formats_video_request_for_requested_dimensions() {
        assert_eq!(video_request(1920, 1080), "CMD /v2/video.4?1920x1080");
    }

    #[test]
    fn parses_dimensions_from_droidcam_video_header() {
        assert_eq!(
            parse_video_header(&[0x07, 0x80, 0x04, 0x38, 0, 0, 0, 0, 0]),
            Ok((1920, 1080))
        );
    }

    #[test]
    fn identifies_http_response_instead_of_video_header() {
        let error = parse_video_header(b"HTTP/1.1 ")
            .expect_err("an HTTP response is not a DroidCam video header");
        assert!(error.contains("returned an HTTP response"));
        assert!(error.contains("HTTP/1.1"));
    }

    #[test]
    fn rejects_invalid_dimensions_and_jpeg_frame_lengths() {
        assert!(validate_dimensions(0, 1080).is_err());
        assert!(parse_video_header(&[0; 9]).is_err());
        assert!(read_jpeg_frame(&mut Cursor::new(0_u32.to_le_bytes())).is_err());
        assert!(read_jpeg_frame(&mut Cursor::new(u32::MAX.to_le_bytes())).is_err());
        let truncated = [3_u32.to_le_bytes().as_slice(), &[0xff]].concat();
        assert!(read_jpeg_frame(&mut Cursor::new(truncated)).is_err());
    }

    #[test]
    fn reads_little_endian_length_prefixed_jpeg_frames() {
        let mut stream =
            Cursor::new([3_u32.to_le_bytes().as_slice(), &[0xff, 0xd8, 0xd9]].concat());
        assert_eq!(read_jpeg_frame(&mut stream).unwrap(), [0xff, 0xd8, 0xd9]);
    }
}
