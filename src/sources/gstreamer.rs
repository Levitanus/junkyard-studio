use std::fs;

use gst::prelude::*;
use gstreamer as gst;
use gstreamer_app as gst_app;

use crate::sources::{SourceKind, droidcam, jack, scrcpy, v4l2};

pub struct Capture {
    pub runtime: Runtime,
    pub sink: gst_app::AppSink,
    pub is_audio: bool,
}

pub struct Runtime {
    pub pipeline: gst::Pipeline,
    pub tee: gst::Element,
    pub scrcpy: Option<scrcpy::Running>,
}

impl Runtime {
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
    let label = source.label();
    let (description, is_audio, phone_config) = match source {
        SourceKind::Camera { path, modes, .. } => {
            if let Some(mode) = modes.first() {
                log::debug!("Starting V4L2 source '{path}' with mode: {}", mode.label());
            } else {
                log::warn!("V4L2 source '{path}' reported no modes; using defaults");
            }
            (v4l2::pipeline_description(path, modes.first()), false, None)
        }
        SourceKind::PhoneCamera { serial, cameras, .. } => (
            String::new(),
            false,
            Some(scrcpy::camera_config(serial, cameras)?),
        ),
        SourceKind::PhoneDisplay { serial, .. } => (
            String::new(),
            false,
            Some(scrcpy::display_config(serial)),
        ),
        SourceKind::DroidCam { name, .. } => return Err(droidcam::unavailable_message(name)),
        SourceKind::Screen => (
            "ximagesrc use-damage=false show-pointer=true ! videoconvert ! video/x-raw,format=RGBA,framerate=30/1 ! tee name=capture_tee capture_tee. ! queue leaky=downstream max-size-buffers=1 ! appsink name=preview_sink max-buffers=1 drop=true sync=true".into(),
            false,
            None,
        ),
        SourceKind::JackAudio => (jack::pipeline_description().into(), true, None),
    };

    let (description, scrcpy_runtime) = if let Some(config) = &phone_config {
        let running = scrcpy::launch(config)?;
        let description = scrcpy::pipeline_description(running.read_fd);
        (description, Some(running))
    } else {
        (description, None)
    };

    log::debug!("GStreamer pipeline for '{label}': {description}");
    let element = gst::parse::launch(&description).map_err(|error| {
        log::error!("Could not parse pipeline for '{label}': {error}");
        error.to_string()
    })?;
    let pipeline = element
        .downcast::<gst::Pipeline>()
        .map_err(|_| "GStreamer did not create a pipeline".to_string())?;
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
    log::info!("Started GStreamer pipeline for '{label}'");
    Ok(Capture {
        runtime: Runtime {
            pipeline,
            tee,
            scrcpy: scrcpy_runtime,
        },
        sink,
        is_audio,
    })
}

pub fn start_capture_with_mode(
    source: &SourceKind,
    mode: &v4l2::CameraMode,
    clock: &gst::Clock,
    shared_base_time: gst::ClockTime,
) -> Result<Capture, String> {
    let SourceKind::Camera {
        path,
        name,
        controls,
        ..
    } = source
    else {
        return Err("Cannot apply a V4L2 mode to a non-camera source".into());
    };
    let configured_source = SourceKind::Camera {
        path: path.clone(),
        name: name.clone(),
        controls: controls.clone(),
        modes: vec![mode.clone()],
    };
    start_capture(&configured_source, clock, shared_base_time)
}

#[cfg(test)]
mod tests {
    use crate::sources::v4l2::{self, CameraMode};

    #[test]
    fn camera_pipeline_has_one_recording_tee() {
        let description = v4l2::pipeline_description("/dev/video0", None);
        assert_eq!(description.matches("tee name=capture_tee").count(), 1);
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
        assert!(description.contains("capsfilter name=camera_mode"));
        assert_eq!(description.matches("tee name=capture_tee").count(), 1);
    }
}
