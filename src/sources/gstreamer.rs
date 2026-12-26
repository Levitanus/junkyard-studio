use std::{
    fs,
    sync::{Arc, Mutex},
    time::Instant,
};

use gst::prelude::*;
use gstreamer as gst;
use gstreamer_app as gst_app;

use crate::sources::{SourceKind, jack, phonecam, scrcpy, v4l2};

pub struct Capture {
    pub runtime: Runtime,
    pub sink: gst_app::AppSink,
    pub is_audio: bool,
    pub phonecam_controls: phonecam::CameraControls,
}

#[derive(Clone, Copy, Debug)]
pub enum RecordingVideoFormat {
    H264,
    Jpeg,
    Vp9,
}

pub struct Runtime {
    pub pipeline: gst::Pipeline,
    pub tee: gst::Element,
    pub recording_tee: Option<gst::Element>,
    pub recording_video_format: Option<RecordingVideoFormat>,
    pub source_offset: gst::Element,
    pub preview_offset: gst::Element,
    pub preview_delay: gst::Element,
    pub scrcpy: Option<scrcpy::Running>,
    pub phonecam: Option<phonecam::Running>,
}

impl Runtime {
    pub fn set_offset_ms(&self, offset_ms: i64) {
        let offset_ns = offset_ms.saturating_mul(1_000_000);
        self.source_offset.set_property("ts-offset", offset_ns);
        self.preview_offset
            .set_property("ts-offset", offset_ns.saturating_neg());
        // The preview is a latest-frame monitor, not a timestamp-aware compositor.
        // Hold up to two seconds of frames here so the visual preview itself reflects
        // positive normalized offsets without allowing unbounded raw-frame buffering.
        let preview_delay_ns = offset_ns.clamp(0, 2_000_000_000) as u64;
        self.preview_delay
            .set_property("min-threshold-time", preview_delay_ns);
    }
}

impl Runtime {
    pub fn check_health(&mut self) -> Result<(), String> {
        if let Some(scrcpy) = &mut self.scrcpy {
            scrcpy.check()?;
        }
        if let Some(phonecam) = &self.phonecam {
            phonecam.check()?;
        }
        Ok(())
    }

    pub fn stop(self, source_label: &str) {
        match self.pipeline.set_state(gst::State::Null) {
            Ok(_) => {
                let (result, state, pending) = self.pipeline.state(gst::ClockTime::from_seconds(5));
                if let Err(error) = result {
                    log::warn!("Could not wait for '{source_label}' to stop: {error}");
                } else if state != gst::State::Null {
                    log::warn!(
                        "Pipeline for '{source_label}' did not stop (state={state:?}, pending={pending:?})"
                    );
                }
            }
            Err(error) => {
                log::warn!("Could not stop '{source_label}' pipeline: {error}");
            }
        }
        if let Some(scrcpy) = self.scrcpy {
            scrcpy::stop(scrcpy, source_label);
        }
        if let Some(phonecam) = self.phonecam {
            phonecam::stop(phonecam, source_label);
        }
    }
}

pub fn discover_cameras() -> Vec<SourceKind> {
    log::debug!("Discovering GStreamer video devices");
    let mut sources = Vec::new();
    let monitor = gst::DeviceMonitor::new();
    if monitor.add_filter(Some("Video/Source"), None).is_none() {
        log::warn!("Could not add GStreamer video device filter");
    }
    match monitor.start() {
        Ok(()) => {
            for device in monitor.devices() {
                let Some(properties) = device.properties() else {
                    log::debug!(
                        "Skipping device '{}' without properties",
                        device.display_name()
                    );
                    continue;
                };
                if let Ok(path) = properties.get::<String>("device.path") {
                    let name = device.display_name().to_string();
                    log::info!("Discovered camera '{name}' at '{path}'");
                    sources.push(v4l2_source(path, name));
                } else {
                    log::debug!(
                        "Skipping GStreamer video device '{}' without device.path",
                        device.display_name()
                    );
                }
            }
            monitor.stop();
        }
        Err(error) => log::warn!("Could not start GStreamer device discovery: {error}"),
    }

    match fs::read_dir("/dev") {
        Ok(devices) => {
            for entry in devices {
                let entry = match entry {
                    Ok(entry) => entry,
                    Err(error) => {
                        log::warn!("Could not read /dev entry: {error}");
                        continue;
                    }
                };
                let name = entry.file_name().to_string_lossy().to_string();
                if !name.starts_with("video")
                    || !name[5..]
                        .chars()
                        .all(|character| character.is_ascii_digit())
                {
                    continue;
                }
                let path = entry.path().to_string_lossy().to_string();
                if !sources.iter().any(
                    |source| matches!(source, SourceKind::Camera { path: existing, .. } if existing == &path),
                ) {
                    log::info!("Discovered V4L2 device '{path}' from /dev");
                    let source =
                        v4l2_source(path.clone(), format!("V4L2 virtual camera · {path}"));
                    if matches!(
                        &source,
                        SourceKind::Camera { modes, controls, .. }
                            if modes.is_empty() && controls.is_empty()
                    ) {
                        log::debug!(
                            "Skipping V4L2 node '{path}' with no accessible capture modes or controls"
                        );
                    } else {
                        sources.push(source);
                    }
                }
            }
        }
        Err(error) => log::warn!("Could not enumerate /dev for V4L2 sources: {error}"),
    }
    sources
}

fn v4l2_source(path: String, name: String) -> SourceKind {
    SourceKind::Camera {
        modes: v4l2::probe_camera_modes(&path),
        controls: v4l2::probe_controls(&path),
        path,
        name,
    }
}

pub fn start_capture(
    source: &SourceKind,
    clock: &gst::Clock,
    shared_base_time: gst::ClockTime,
) -> Result<Capture, String> {
    start_capture_with_offset(source, clock, shared_base_time, 0)
}

pub fn start_capture_with_offset(
    source: &SourceKind,
    clock: &gst::Clock,
    shared_base_time: gst::ClockTime,
    offset_ns: i64,
) -> Result<Capture, String> {
    let label = source.label();
    let mut phonecam_stream = None;
    let mut phonecam_controls = phonecam::CameraControls::default();
    let (description, is_audio, phone_config, recording_video_format) = match source {
        SourceKind::Camera { path, modes, .. } => {
            if let Some(mode) = modes.first() {
                log::debug!("Starting V4L2 source '{path}' with mode: {}", mode.label());
            } else {
                log::warn!("V4L2 source '{path}' reported no modes; using defaults");
            }
            let mode = modes.first();
            (
                v4l2::pipeline_description(path, mode),
                false,
                None,
                mode.filter(|mode| mode.format == "MJPG")
                    .map(|_| RecordingVideoFormat::Jpeg),
            )
        }
        SourceKind::PhoneCamera { serial, cameras, .. } => (
            String::new(),
            false,
            Some(scrcpy::camera_config(serial, cameras)?),
            None,
        ),
        SourceKind::PhoneDisplay { serial, .. } => (
            String::new(),
            false,
            Some(scrcpy::display_config(serial)),
            None,
        ),
        SourceKind::PhoneCameraApp { serial, .. } => {
            if !scrcpy::has_h264_decoder() {
                return Err(
                    "GStreamer cannot decode H.264; install an H.264 decoder before using the local Android camera app"
                        .into(),
                );
            }
            let stream = phonecam::connect(serial)?;
            let description =
                phonecam_pipeline_description(stream.width, stream.height, stream.fps);
            phonecam_controls = stream.controls.clone();
            phonecam_stream = Some(stream);
            (description, false, None, Some(RecordingVideoFormat::H264))
        }
        SourceKind::Screen => (
            "ximagesrc use-damage=false show-pointer=true ! videoconvert ! video/x-raw,format=RGBA,framerate=30/1 ! tee name=capture_tee capture_tee. ! queue leaky=downstream max-size-buffers=1 ! appsink name=preview_sink max-buffers=1 drop=true sync=true".into(),
            false,
            None,
            None,
        ),
        SourceKind::JackAudio => (jack::pipeline_description().into(), true, None, None),
    };

    let (description, scrcpy_runtime, recording_video_format) = if let Some(config) = &phone_config
    {
        let running = scrcpy::launch(config)?;
        let description = scrcpy::pipeline_description(running.read_fd);
        let recording_video_format = match running.codec {
            "h264" => Some(RecordingVideoFormat::H264),
            "vp9" => Some(RecordingVideoFormat::Vp9),
            _ => None,
        };
        (description, Some(running), recording_video_format)
    } else {
        (description, None, recording_video_format)
    };

    let description = if description.contains("tee name=recording_tee") {
        description.replace(
            "tee name=recording_tee",
            "identity name=source_offset ! tee name=recording_tee",
        )
    } else {
        description.replace(
            "tee name=capture_tee",
            "identity name=source_offset ! tee name=capture_tee",
        )
    };
    let description = description.replace(
        "capture_tee. ! queue leaky=downstream max-size-buffers=1 !",
        "capture_tee. ! identity name=preview_offset ! queue name=preview_delay leaky=upstream max-size-buffers=0 max-size-bytes=0 max-size-time=2100000000 min-threshold-time=0 !",
    );
    let description = description.replace(
        "capture_tee. ! queue leaky=downstream max-size-buffers=4 !",
        "capture_tee. ! identity name=preview_offset ! queue name=preview_delay leaky=upstream max-size-buffers=0 max-size-bytes=0 max-size-time=2100000000 min-threshold-time=0 !",
    );
    let description = description.replace(
        "tee name=capture_tee capture_tee. ! videoconvert",
        "tee name=capture_tee capture_tee. ! identity name=preview_offset ! queue name=preview_delay leaky=upstream max-size-buffers=0 max-size-bytes=0 max-size-time=2100000000 min-threshold-time=0 ! videoconvert",
    );
    let description = description.replace(
        "tee name=capture_tee capture_tee. ! appsink name=audio_sink",
        "tee name=capture_tee capture_tee. ! identity name=preview_offset ! queue name=preview_delay leaky=upstream max-size-buffers=0 max-size-bytes=0 max-size-time=2100000000 min-threshold-time=0 ! appsink name=audio_sink",
    );
    let description = description.replace(
        "tee name=capture_tee capture_tee. ! appsink name=preview_sink",
        "tee name=capture_tee capture_tee. ! identity name=preview_offset ! queue name=preview_delay leaky=upstream max-size-buffers=0 max-size-bytes=0 max-size-time=2100000000 min-threshold-time=0 ! appsink name=preview_sink",
    );
    log::debug!("GStreamer pipeline for '{label}': {description}");
    let element = gst::parse::launch(&description).map_err(|error| {
        log::error!("Could not parse pipeline for '{label}': {error}");
        error.to_string()
    })?;
    let pipeline = element
        .downcast::<gst::Pipeline>()
        .map_err(|_| "GStreamer did not create a pipeline".to_string())?;
    if phone_config.is_some() {
        let decoder_bin = pipeline
            .by_name("scrcpy_decodebin")
            .ok_or_else(|| "Scrcpy decodebin is missing".to_string())?
            .downcast::<gst::Bin>()
            .map_err(|_| "Scrcpy decodebin is not a GStreamer bin".to_string())?;
        decoder_bin.connect_element_added(|_, child| {
            let factory = child
                .factory()
                .map(|factory| factory.name().to_string())
                .unwrap_or_else(|| "<no factory>".into());
            log::info!(
                "Scrcpy decodebin added element '{}' (factory '{}')",
                child.name(),
                factory
            );
        });
    }
    pipeline
        .set_clock(Some(clock))
        .map_err(|error| error.to_string())?;
    pipeline.set_start_time(gst::ClockTime::NONE);
    pipeline.set_base_time(shared_base_time);

    let sink_name = if is_audio {
        "audio_sink"
    } else {
        "preview_sink"
    };
    let sink = pipeline
        .by_name(sink_name)
        .ok_or_else(|| format!("Missing {sink_name}"))?
        .downcast::<gst_app::AppSink>()
        .map_err(|_| "Invalid appsink element".to_string())?;
    let tee = pipeline
        .by_name("capture_tee")
        .ok_or_else(|| "Capture tee missing".to_string())?;
    let recording_tee = if recording_video_format.is_some() {
        Some(
            pipeline
                .by_name("recording_tee")
                .ok_or_else(|| "Compressed recording tee missing".to_string())?,
        )
    } else {
        None
    };
    let source_offset = pipeline
        .by_name("source_offset")
        .ok_or_else(|| "Source timestamp offset element missing".to_string())?;
    source_offset.set_property("ts-offset", offset_ns);
    let preview_offset = pipeline
        .by_name("preview_offset")
        .ok_or_else(|| "Preview timestamp offset element missing".to_string())?;
    preview_offset.set_property("ts-offset", offset_ns.saturating_neg());
    let preview_delay = pipeline
        .by_name("preview_delay")
        .ok_or_else(|| "Preview delay queue element missing".to_string())?;
    preview_delay.set_property("min-threshold-time", offset_ns.max(0) as u64);
    if phone_config.is_some() {
        let tee_sink = tee
            .static_pad("sink")
            .ok_or_else(|| "Scrcpy capture tee has no sink pad".to_string())?;
        let rate_window = Arc::new(Mutex::new((Instant::now(), 0_u64)));
        tee_sink.add_probe(gst::PadProbeType::BUFFER, move |_, info| {
            if info.buffer().is_some()
                && let Ok(mut window) = rate_window.lock()
            {
                window.1 += 1;
                let elapsed = window.0.elapsed();
                if elapsed >= std::time::Duration::from_secs(5) {
                    let fps = window.1 as f64 / elapsed.as_secs_f64();
                    log::info!("Scrcpy decoded frame rate before tee branches: {fps:.1} fps");
                    *window = (Instant::now(), 0);
                }
            }
            gst::PadProbeReturn::Ok
        });
    }
    let phonecam_appsrc = if phonecam_stream.is_some() {
        Some(
            pipeline
                .by_name("phonecam_source")
                .ok_or_else(|| "Android camera appsrc element missing".to_string())?
                .downcast::<gst_app::AppSrc>()
                .map_err(|_| "Invalid Android camera appsrc element".to_string())?,
        )
    } else {
        None
    };
    if let Err(error) = pipeline.set_state(gst::State::Playing) {
        log::error!("Pipeline for '{label}' failed to enter PLAYING: {error}");
        let cleanup = pipeline.set_state(gst::State::Null);
        let (cleanup_result, state, pending) = pipeline.state(gst::ClockTime::from_seconds(5));
        let cleanup_detail = match (cleanup, cleanup_result) {
            (Ok(_), Ok(_)) if state == gst::State::Null => String::new(),
            (Err(error), _) => format!("; cleanup failed: {error}"),
            (_, Err(error)) => format!("; waiting for cleanup failed: {error}"),
            _ => format!("; pipeline remained in {state:?} (pending {pending:?})"),
        };
        return Err(format!(
            "{label} failed to enter PLAYING: {error}{cleanup_detail}"
        ));
    }
    let phonecam_runtime = match (phonecam_stream, phonecam_appsrc) {
        (Some(stream), Some(appsrc)) => match stream.start(appsrc) {
            Ok(running) => Some(running),
            Err(error) => {
                let _ = pipeline.set_state(gst::State::Null);
                return Err(error);
            }
        },
        (None, None) => None,
        _ => {
            let _ = pipeline.set_state(gst::State::Null);
            return Err("Android camera stream pipeline was not configured consistently".into());
        }
    };
    log::info!("Started GStreamer pipeline for '{label}'");
    Ok(Capture {
        runtime: Runtime {
            pipeline,
            tee,
            recording_tee,
            recording_video_format,
            source_offset,
            preview_offset,
            preview_delay,
            scrcpy: scrcpy_runtime,
            phonecam: phonecam_runtime,
        },
        sink,
        is_audio,
        phonecam_controls,
    })
}

pub fn start_capture_with_mode(
    source: &SourceKind,
    mode: &v4l2::CameraMode,
    clock: &gst::Clock,
    shared_base_time: gst::ClockTime,
) -> Result<Capture, String> {
    let configured_source = match source {
        SourceKind::Camera {
            path,
            name,
            controls,
            ..
        } => SourceKind::Camera {
            path: path.clone(),
            name: name.clone(),
            controls: controls.clone(),
            modes: vec![mode.clone()],
        },
        _ => return Err("Cannot apply a V4L2 mode to a non-camera source".into()),
    };
    start_capture(&configured_source, clock, shared_base_time)
}

fn phonecam_pipeline_description(width: u32, height: u32, fps: u32) -> String {
    format!(
        "appsrc name=phonecam_source is-live=true format=time do-timestamp=false block=true max-bytes=67108864 caps=\"video/x-h264,stream-format=byte-stream,alignment=au,width={width},height={height},framerate={fps}/1\" ! h264parse ! video/x-h264,stream-format=avc,alignment=au ! tee name=recording_tee recording_tee. ! queue ! decodebin ! videoconvert ! video/x-raw,format=RGBA ! tee name=capture_tee capture_tee. ! identity name=preview_offset ! queue name=preview_delay leaky=upstream max-size-buffers=0 max-size-bytes=0 max-size-time=2100000000 min-threshold-time=0 ! appsink name=preview_sink max-buffers=1 drop=true sync=true"
    )
}

#[cfg(test)]
mod tests {
    use crate::sources::{
        scrcpy,
        v4l2::{self, CameraMode},
    };

    #[test]
    fn camera_pipeline_has_one_recording_tee() {
        let description = v4l2::pipeline_description("/dev/video0", None);
        assert_eq!(description.matches("tee name=capture_tee").count(), 1);
    }

    #[test]
    fn camera_pipeline_has_a_bounded_offset_preview_queue() {
        let description = v4l2::pipeline_description("/dev/video0", None)
            .replace("tee name=capture_tee", "identity name=source_offset ! tee name=capture_tee")
            .replace(
                "capture_tee. ! queue leaky=downstream max-size-buffers=1 !",
                "capture_tee. ! identity name=preview_offset ! queue name=preview_delay leaky=upstream max-size-buffers=0 max-size-bytes=0 max-size-time=2100000000 min-threshold-time=0 !",
            );
        assert!(description.contains("identity name=preview_offset"));
        assert!(description.contains("queue name=preview_delay"));
        assert!(description.contains("max-size-time=2100000000"));
    }

    #[test]
    fn camera_caps_are_applied_before_the_single_tee() {
        let mode = CameraMode {
            width: 640,
            height: 480,
            fps: 30,
            format: "YUYV".into(),
        };
        let description = v4l2::pipeline_description("/dev/video0", Some(&mode));
        assert!(
            description
                .contains("caps=video/x-raw,format=YUY2,width=640,height=480,framerate=30/1")
        );
        assert!(!description.contains("decodebin"));
        assert!(description.contains("capsfilter name=camera_mode"));
        assert_eq!(description.matches("tee name=capture_tee").count(), 1);
    }

    #[test]
    fn mjpeg_camera_mode_is_decoded_before_conversion() {
        gstreamer::init().expect("GStreamer should initialize for pipeline test");
        let mode = CameraMode {
            width: 1920,
            height: 1080,
            fps: 30,
            format: "MJPG".into(),
        };
        let description = v4l2::pipeline_description("/dev/video8", Some(&mode));
        assert!(description.contains("caps=image/jpeg,width=1920,height=1080,framerate=30/1"));
        assert!(description.contains("! decodebin ! videoconvert"));
        let runtime_description = description
            .replace(
                "tee name=recording_tee",
                "identity name=source_offset ! tee name=recording_tee",
            )
            .replace(
                "capture_tee. ! queue leaky=downstream max-size-buffers=1 !",
                "capture_tee. ! identity name=preview_offset ! queue name=preview_delay leaky=upstream max-size-buffers=0 max-size-bytes=0 max-size-time=2100000000 min-threshold-time=0 !",
            );
        assert!(gstreamer::parse::launch(&runtime_description).is_ok());
    }

    #[test]
    fn local_android_camera_pipeline_decodes_h264_appsrc_frames() {
        gstreamer::init().expect("GStreamer should initialize for pipeline test");
        let description = super::phonecam_pipeline_description(1280, 720, 30);
        assert!(description.contains("video/x-h264,stream-format=byte-stream,alignment=au"));
        assert!(description.contains("width=1280,height=720,framerate=30/1"));
        assert!(description.contains("! h264parse ! video/x-h264,stream-format=avc,alignment=au"));
        assert!(description.contains("tee name=recording_tee"));
        assert!(description.contains("! decodebin ! videoconvert"));
        assert!(description.contains("name=phonecam_source"));
        assert_eq!(description.matches("tee name=capture_tee").count(), 1);
        assert!(
            gstreamer::parse::launch(&description).is_ok(),
            "local Android H.264 pipeline should parse"
        );
    }

    #[test]
    fn scrcpy_pipeline_branches_encoded_video_before_decoder() {
        let description = scrcpy::pipeline_description(42);
        let recording_tee = description.find("tee name=recording_tee").unwrap();
        let decoder = description.find("decodebin name=scrcpy_decodebin").unwrap();
        assert!(recording_tee < decoder);
        assert!(description.contains("scrcpy_demux.video_0"));
    }
}
