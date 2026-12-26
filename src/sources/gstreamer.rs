use std::{
    fs,
    sync::{Arc, Mutex},
};

use gst::prelude::*;
use gstreamer as gst;
use gstreamer_app as gst_app;
use gstreamer_video::{ValidVideoTimeCode, VideoTimeCodeFlags, VideoTimeCodeMeta};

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
}

#[derive(Clone, Copy, Debug, Default)]
pub struct TimecodeRange {
    pub start_frame: Option<u64>,
    pub end_frame_exclusive: Option<u64>,
    pub drift_ppm: Option<f64>,
    pub drift_scale: Option<f64>,
    pub max_sync_residual_ns: Option<u64>,
    pub drift_sample_count: u64,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct DriftEstimate {
    pub scale: f64,
    pub drift_ppm: f64,
    pub max_residual_ns: u64,
    pub sample_count: usize,
}

/// Fits `session = offset + scale * source` over the *whole* take.
///
/// Samples are taken at least `spacing` apart in source time. When the buffer
/// is full, every other sample is dropped and the spacing doubles, so memory
/// stays bounded while the fit still spans first-to-last frame. Fitting only a
/// recent window would make long-take estimates dominated by arrival jitter.
pub struct ClockDriftEstimator {
    samples: Vec<(u64, u64)>,
    spacing_ns: u64,
}

const DRIFT_MAX_SAMPLES: usize = 256;

impl Default for ClockDriftEstimator {
    fn default() -> Self {
        Self {
            samples: Vec::new(),
            spacing_ns: 2_000_000_000,
        }
    }
}

pub fn map_source_pts_to_session_ns(
    first_source_pts_ns: u64,
    first_session_ns: u64,
    source_pts_ns: u64,
    scale: f64,
) -> u64 {
    let source_elapsed_ns = source_pts_ns.saturating_sub(first_source_pts_ns);
    first_session_ns.saturating_add((source_elapsed_ns as f64 * scale.max(0.0)) as u64)
}

pub fn session_ns_to_timecode_frame(session_ns: u64, timecode_fps: u32) -> u64 {
    if timecode_fps == 0 {
        return 0;
    }
    ((u128::from(session_ns) * u128::from(timecode_fps) + 500_000_000) / 1_000_000_000)
        .min(u64::MAX as u128) as u64
}

impl ClockDriftEstimator {
    pub fn observe(
        &mut self,
        source_elapsed_ns: u64,
        session_elapsed_ns: u64,
    ) -> Option<DriftEstimate> {
        if let Some((source, _)) = self.samples.last() {
            // Source time went backwards (PTS reset): ignore rather than corrupt the fit.
            if source_elapsed_ns < *source
                || source_elapsed_ns.saturating_sub(*source) < self.spacing_ns
            {
                return self.estimate();
            }
        }
        self.samples.push((source_elapsed_ns, session_elapsed_ns));
        if self.samples.len() > DRIFT_MAX_SAMPLES {
            let mut index = 0;
            self.samples.retain(|_| {
                let keep = index % 2 == 0;
                index += 1;
                keep
            });
            self.spacing_ns = self.spacing_ns.saturating_mul(2);
        }
        self.estimate()
    }

    pub fn estimate(&self) -> Option<DriftEstimate> {
        if self.samples.len() < 3 {
            return None;
        }
        let origin_source = self.samples[0].0 as f64;
        let origin_session = self.samples[0].1 as f64;
        let points = self
            .samples
            .iter()
            .map(|(source, session)| {
                (
                    *source as f64 - origin_source,
                    *session as f64 - origin_session,
                )
            })
            .collect::<Vec<_>>();
        let count = points.len() as f64;
        let mean_x = points.iter().map(|(x, _)| x).sum::<f64>() / count;
        let mean_y = points.iter().map(|(_, y)| y).sum::<f64>() / count;
        let var_x = points
            .iter()
            .map(|(x, _)| (x - mean_x) * (x - mean_x))
            .sum::<f64>();
        if var_x <= 0.0 {
            return None;
        }
        let scale = points
            .iter()
            .map(|(x, y)| (x - mean_x) * (y - mean_y))
            .sum::<f64>()
            / var_x;
        if !scale.is_finite() || !(0.999..=1.001).contains(&scale) {
            return None;
        }
        let intercept = mean_y - scale * mean_x;
        let max_residual_ns = points
            .iter()
            .map(|(x, y)| (y - intercept - scale * x).abs())
            .fold(0.0_f64, f64::max)
            .min(u64::MAX as f64) as u64;
        Some(DriftEstimate {
            scale,
            drift_ppm: (scale - 1.0) * 1_000_000.0,
            max_residual_ns,
            sample_count: points.len(),
        })
    }
}

pub fn attach_timecode_probe(
    pad: &gst::Pad,
    fps: gst::Fraction,
    clock: gst::Clock,
    base_time: gst::ClockTime,
    recording_start_running_ns: u64,
    configured_offset_ms: i64,
    timecode_start_frame: u64,
    range: std::sync::Arc<std::sync::Mutex<TimecodeRange>>,
) -> Result<(), String> {
    if fps.numer() <= 0 || fps.denom() <= 0 {
        return Err("Cannot attach SMPTE timecode for an invalid video frame rate".into());
    }
    let first_source_pts_ns = Arc::new(Mutex::new(None));
    let first_source_anchor = first_source_pts_ns.clone();
    let estimator = Arc::new(Mutex::new(ClockDriftEstimator::default()));
    let estimator_state = estimator.clone();
    let first_session_elapsed_ns = Arc::new(Mutex::new(None));
    let first_session_anchor = first_session_elapsed_ns.clone();
    let last_timecode_frame = Arc::new(Mutex::new(None::<u64>));
    let last_timecode_state = last_timecode_frame.clone();
    pad.add_probe(gst::PadProbeType::BUFFER, move |_, info| {
        let Some(buffer) = info.buffer() else {
            return gst::PadProbeReturn::Ok;
        };
        let Some(pts) = buffer.pts() else {
            return gst::PadProbeReturn::Ok;
        };
        let clock_running_ns = clock.time().nseconds().saturating_sub(base_time.nseconds());
        let observed_session_elapsed_ns = i128::from(clock_running_ns)
            .saturating_sub(i128::from(recording_start_running_ns))
            .saturating_add(configured_offset_ms.saturating_mul(1_000_000).into())
            .max(0) as u64;
        let source_pts_ns = pts.nseconds();
        let first_pts = {
            let Ok(mut first_pts) = first_source_anchor.lock() else {
                return gst::PadProbeReturn::Ok;
            };
            *first_pts.get_or_insert(source_pts_ns)
        };
        let first_session_ns = {
            let Ok(mut first_session) = first_session_anchor.lock() else {
                return gst::PadProbeReturn::Ok;
            };
            *first_session.get_or_insert(observed_session_elapsed_ns)
        };
        let source_elapsed_ns = source_pts_ns.saturating_sub(first_pts);
        let session_elapsed_from_anchor =
            observed_session_elapsed_ns.saturating_sub(first_session_ns);
        let drift = {
            let Ok(mut estimator) = estimator_state.lock() else {
                return gst::PadProbeReturn::Ok;
            };
            estimator.observe(source_elapsed_ns, session_elapsed_from_anchor)
        };
        let scale = drift.map_or(1.0, |estimate| estimate.scale);
        // Anchor the first frame at the take-relative session time it reached the
        // muxer (which already includes the source's configured offset), then
        // advance by drift-corrected source PTS so arrival jitter does not leak
        // into later frames.
        let mapped_session_ns =
            map_source_pts_to_session_ns(first_pts, first_session_ns, source_pts_ns, scale);
        let timecode_rate = gst::Fraction::new(30, 1);
        let calculated_frame = timecode_start_frame
            .saturating_add(session_ns_to_timecode_frame(mapped_session_ns, 30));
        let timecode_frame = {
            let Ok(mut previous) = last_timecode_state.lock() else {
                return gst::PadProbeReturn::Ok;
            };
            let frame = previous.map_or(calculated_frame, |last| last.max(calculated_frame));
            *previous = Some(frame);
            frame as i64
        };
        let mut timecode = match ValidVideoTimeCode::new(
            timecode_rate,
            None,
            VideoTimeCodeFlags::empty(),
            0,
            0,
            0,
            0,
            0,
        ) {
            Ok(timecode) => timecode,
            Err(error) => {
                log::warn!("Could not initialize frame timecode: {error}");
                return gst::PadProbeReturn::Ok;
            }
        };
        timecode.add_frames(timecode_frame);
        let Some(buffer) = info.buffer_mut() else {
            return gst::PadProbeReturn::Ok;
        };
        VideoTimeCodeMeta::add(buffer.make_mut(), &timecode);
        if let Ok(mut range) = range.lock() {
            let mapped_frame = timecode_frame as u64;
            let had_range = range.start_frame.is_some();
            range.start_frame = Some(
                range
                    .start_frame
                    .map_or(mapped_frame, |start| start.min(mapped_frame)),
            );
            range.end_frame_exclusive = Some(if had_range {
                range
                    .end_frame_exclusive
                    .unwrap_or(0)
                    .max(mapped_frame.saturating_add(1))
            } else {
                mapped_frame.saturating_add(1)
            });
            if let Some(estimate) = drift {
                range.drift_ppm = Some(estimate.drift_ppm);
                range.max_sync_residual_ns = Some(estimate.max_residual_ns);
                range.drift_sample_count = estimate.sample_count as u64;
            }
        }
        gst::PadProbeReturn::Ok
    });
    Ok(())
}

/// Measures the phone clock against the shared host clock using the scrcpy
/// *preview* stream. The native recorder runs as a separate scrcpy process, but
/// both get PTS from the same device monotonic clock, so this fit describes
/// how the native file's timestamps run relative to the session.
pub fn attach_drift_probe(
    pad: &gst::Pad,
    clock: gst::Clock,
    base_time: gst::ClockTime,
    range: Arc<Mutex<TimecodeRange>>,
) -> Option<gst::PadProbeId> {
    let estimator = Mutex::new(ClockDriftEstimator::default());
    let anchor = Mutex::new(None::<(u64, u64)>);
    pad.add_probe(gst::PadProbeType::BUFFER, move |_, info| {
        let Some(pts) = info.buffer().and_then(|buffer| buffer.pts()) else {
            return gst::PadProbeReturn::Ok;
        };
        let host_ns = clock.time().nseconds().saturating_sub(base_time.nseconds());
        let Ok(mut anchor) = anchor.lock() else {
            return gst::PadProbeReturn::Ok;
        };
        let (first_pts, first_host) = *anchor.get_or_insert((pts.nseconds(), host_ns));
        let estimate = estimator.lock().ok().and_then(|mut estimator| {
            estimator.observe(
                pts.nseconds().saturating_sub(first_pts),
                host_ns.saturating_sub(first_host),
            )
        });
        if let (Some(estimate), Ok(mut range)) = (estimate, range.lock()) {
            range.drift_ppm = Some(estimate.drift_ppm);
            range.drift_scale = Some(estimate.scale);
            range.max_sync_residual_ns = Some(estimate.max_residual_ns);
            range.drift_sample_count = estimate.sample_count as u64;
        }
        gst::PadProbeReturn::Ok
    })
}

pub struct RemuxResult {
    pub frames: u64,
    pub start_frame: u64,
    pub end_frame: u64,
    pub duration_ns: u64,
}

fn native_last_video_pts(input: &std::path::Path) -> Result<u64, String> {
    let escaped = input
        .to_string_lossy()
        .replace('\\', "\\\\")
        .replace('"', "\\\"");
    let description = format!(
        "filesrc location=\"{escaped}\" ! matroskademux name=demux demux.video_0 ! h264parse ! identity name=inspect ! fakesink sync=false"
    );
    let pipeline = gst::parse::launch(&description)
        .map_err(|error| format!("Could not inspect native scrcpy timestamps: {error}"))?
        .downcast::<gst::Pipeline>()
        .map_err(|_| "Native timestamp inspection did not create a pipeline".to_string())?;
    let last_pts = Arc::new(Mutex::new(None::<(u64, u64)>));
    let observed_pts = last_pts.clone();
    let inspect_pad = pipeline
        .by_name("inspect")
        .and_then(|identity| identity.static_pad("src"))
        .ok_or_else(|| "Native timestamp inspection has no output pad".to_string())?;
    inspect_pad.add_probe(gst::PadProbeType::BUFFER, move |_, info| {
        if let Some(buffer) = info.buffer()
            && let Some(pts) = buffer.pts()
            && let Ok(mut last_pts) = observed_pts.lock()
        {
            let end_ns = pts
                .nseconds()
                .saturating_add(buffer.duration().map_or(0, |duration| duration.nseconds()));
            if last_pts.is_none_or(|(last_pts, _)| pts.nseconds() >= last_pts) {
                *last_pts = Some((pts.nseconds(), end_ns));
            }
        }
        gst::PadProbeReturn::Ok
    });
    pipeline
        .set_state(gst::State::Playing)
        .map_err(|error| format!("Could not start native timestamp inspection: {error}"))?;
    let result = match pipeline.bus() {
        Some(bus) => match bus.timed_pop_filtered(
            gst::ClockTime::from_seconds(600),
            &[gst::MessageType::Eos, gst::MessageType::Error],
        ) {
            Some(message) if message.type_() == gst::MessageType::Eos => Ok(()),
            Some(message) => Err(match message.view() {
                gst::MessageView::Error(error) => {
                    format!("Native timestamp inspection failed: {}", error.error())
                }
                _ => "Native timestamp inspection failed".into(),
            }),
            None => Err("Timed out inspecting native scrcpy timestamps".into()),
        },
        None => Err("Native timestamp inspection has no bus".into()),
    };
    let _ = pipeline.set_state(gst::State::Null);
    result?;
    last_pts
        .lock()
        .map_err(|_| "Native timestamp lock was poisoned".to_string())?
        .map(|(_, end_ns)| end_ns)
        .ok_or_else(|| "Native scrcpy recording contained no timestamped video frames".into())
}

/// Stream-copies a native scrcpy H.264 MKV into a MOV that carries a 30 fps
/// SMPTE `tmcd` track starting at `start_frame`, so NLEs (Resolve) place it on
/// the shared session timeline. When `scale` is given, sample timestamps are
/// rescaled from device-clock to session-clock time to remove measured drift.
/// No re-encoding: frames are byte-identical.
pub fn remux_native_to_timecoded_mov(
    input: &std::path::Path,
    output: &std::path::Path,
    start_frame: u64,
    scale: Option<f64>,
    target_duration_ns: Option<u64>,
) -> Result<RemuxResult, String> {
    let escape = |path: &std::path::Path| {
        path.to_string_lossy()
            .replace('\\', "\\\\")
            .replace('"', "\\\"")
    };
    let description = format!(
        "filesrc location=\"{}\" ! matroskademux name=demux demux.video_0 ! h264parse ! video/x-h264,stream-format=avc,alignment=au ! identity name=retime ! qtmux name=mux force-create-timecode-trak=true ! filesink location=\"{}\"",
        escape(input),
        escape(output)
    );
    let pipeline = gst::parse::launch(&description)
        .map_err(|error| format!("Could not build native remux pipeline: {error}"))?
        .downcast::<gst::Pipeline>()
        .map_err(|_| "Native remux did not create a pipeline".to_string())?;
    let retime_pad = pipeline
        .by_name("retime")
        .and_then(|retime| retime.static_pad("src"))
        .ok_or_else(|| "Native remux pipeline is missing its retime pad".to_string())?;
    let scale = scale.unwrap_or(1.0);
    let last_input_pts = if target_duration_ns.is_some() {
        Some(native_last_video_pts(input)?)
    } else {
        None
    };
    let first_pts = Mutex::new(None::<u64>);
    let stats = Arc::new(Mutex::new((0_u64, None::<u64>, None::<u64>, 0_u64)));
    let probe_stats = stats.clone();
    retime_pad.add_probe(gst::PadProbeType::BUFFER, move |_, info| {
        let Some(buffer) = info.buffer_mut() else {
            return gst::PadProbeReturn::Ok;
        };
        let buffer = buffer.make_mut();
        let Some(pts) = buffer.pts() else {
            return gst::PadProbeReturn::Ok;
        };
        let Ok(mut first) = first_pts.lock() else {
            return gst::PadProbeReturn::Ok;
        };
        let origin = *first.get_or_insert(pts.nseconds());
        let rescale =
            |time: u64| origin.saturating_add((time.saturating_sub(origin) as f64 * scale) as u64);
        let session_pts = rescale(pts.nseconds());
        buffer.set_pts(gst::ClockTime::from_nseconds(session_pts));
        if let Some(dts) = buffer.dts() {
            buffer.set_dts(gst::ClockTime::from_nseconds(rescale(dts.nseconds())));
        }
        if last_input_pts.is_some_and(|end_ns| {
            pts.nseconds()
                .saturating_add(buffer.duration().map_or(0, |duration| duration.nseconds()))
                >= end_ns
        }) && let Some(target_duration_ns) = target_duration_ns
        {
            let elapsed_ns = session_pts.saturating_sub(origin);
            if target_duration_ns > elapsed_ns {
                buffer.set_duration(gst::ClockTime::from_nseconds(
                    target_duration_ns - elapsed_ns,
                ));
            }
        }
        let frame = start_frame.saturating_add(session_ns_to_timecode_frame(
            session_pts.saturating_sub(origin),
            30,
        ));
        if let Ok(mut timecode) = ValidVideoTimeCode::new(
            gst::Fraction::new(30, 1),
            None,
            VideoTimeCodeFlags::empty(),
            0,
            0,
            0,
            0,
            0,
        ) {
            timecode.add_frames(frame as i64);
            VideoTimeCodeMeta::add(buffer, &timecode);
        }
        if let Ok(mut stats) = probe_stats.lock() {
            stats.0 += 1;
            stats.1 = Some(stats.1.map_or(frame, |start: u64| start.min(frame)));
            stats.2 = Some(stats.2.map_or(frame, |end: u64| end.max(frame)));
            if let Some(duration) = buffer.duration() {
                stats.3 = session_pts
                    .saturating_sub(origin)
                    .saturating_add(duration.nseconds());
            }
        }
        gst::PadProbeReturn::Ok
    });
    pipeline
        .set_state(gst::State::Playing)
        .map_err(|error| format!("Could not start native remux: {error}"))?;
    let result = match pipeline.bus() {
        Some(bus) => match bus.timed_pop_filtered(
            gst::ClockTime::from_seconds(600),
            &[gst::MessageType::Eos, gst::MessageType::Error],
        ) {
            Some(message) if message.type_() == gst::MessageType::Eos => Ok(()),
            Some(message) => Err(match message.view() {
                gst::MessageView::Error(error) => format!("Native remux failed: {}", error.error()),
                _ => "Native remux failed".into(),
            }),
            None => Err("Timed out remuxing native scrcpy recording".into()),
        },
        None => Err("Native remux pipeline has no bus".into()),
    };
    let _ = pipeline.set_state(gst::State::Null);
    result?;
    let (frames, start, end, duration_ns) = *stats
        .lock()
        .map_err(|_| "Native remux statistics lock was poisoned".to_string())?;
    match (frames, start, end) {
        (frames, Some(start_frame), Some(end_frame)) if frames > 0 => Ok(RemuxResult {
            frames,
            start_frame,
            end_frame,
            duration_ns,
        }),
        _ => Err("Native scrcpy recording contained no video frames".into()),
    }
}

/// Session frame (30 fps, take-relative) at which a native recording's PTS 0
/// was captured, including the source's configured timeline offset.
pub fn native_start_frame(capture_after_session_start_ns: i128, offset_ms: i64) -> u64 {
    let session_ns = capture_after_session_start_ns
        .saturating_add(i128::from(offset_ms).saturating_mul(1_000_000))
        .max(0);
    session_ns_to_timecode_frame(session_ns.min(u64::MAX as i128) as u64, 30)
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
    pub scrcpy_config: Option<scrcpy::Config>,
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
        SourceKind::PhoneDisplay { serial, .. } => {
            if !scrcpy::has_h264_decoder() {
                return Err(
                    "GStreamer cannot decode the scrcpy display stream; install an H.264 decoder before using this source"
                        .into(),
                );
            }
            (
                String::new(),
                false,
                Some(scrcpy::display_config(serial)),
                None,
            )
        }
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
        SourceKind::JackAudio { input, channels } => {
            (jack::pipeline_description(*input, *channels), true, None, None)
        }
    };

    let (description, scrcpy_runtime, recording_video_format, source_video_format) =
        if let Some(config) = &phone_config {
            let running = scrcpy::launch(config)?;
            let description = scrcpy::pipeline_description(running.read_fd);
            let output_recording_format = if running.codec == "h264" {
                Some(RecordingVideoFormat::H264)
            } else {
                None
            };
            let source_video_format = output_recording_format;
            (
                description,
                Some(running),
                output_recording_format,
                source_video_format,
            )
        } else {
            (
                description,
                None,
                recording_video_format,
                recording_video_format,
            )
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
    let recording_tee = if source_video_format.is_some() {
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
            scrcpy_config: phone_config,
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
    use super::{ClockDriftEstimator, map_source_pts_to_session_ns, session_ns_to_timecode_frame};
    use crate::sources::{
        scrcpy,
        v4l2::{self, CameraMode},
    };

    #[test]
    fn drift_estimator_detects_synthetic_clock_skew() {
        for drift_ppm in [125.0, -220.0] {
            let mut estimator = ClockDriftEstimator::default();
            let mut estimate = None;
            for second in 0..=120_u64 {
                let source_ns = second * 1_000_000_000;
                let session_ns =
                    (source_ns as f64 * (1.0 + drift_ppm / 1_000_000.0)).round() as u64;
                estimate = estimator.observe(source_ns, session_ns);
            }
            let estimate = estimate.expect("sustained samples should produce a drift fit");
            assert!((estimate.drift_ppm - drift_ppm).abs() < 1.0);
            assert_eq!(estimate.max_residual_ns, 0);
        }
    }

    #[test]
    fn drift_estimator_surfaces_timing_residuals() {
        let mut estimator = ClockDriftEstimator::default();
        estimator.observe(0, 0);
        estimator.observe(2_000_000_000, 2_000_000_000);
        let estimate = estimator
            .observe(4_000_000_000, 4_001_000_000)
            .expect("three samples should produce an estimate");
        assert!(estimate.max_residual_ns > 0);
    }

    #[test]
    fn multiple_source_rates_map_to_the_same_session_timecode() {
        let source_a_ns = 3_600_000_000_000_u64;
        let source_b_ns = 3_599_900_000_000_u64;
        let session_a_ns = map_source_pts_to_session_ns(0, 0, source_a_ns, 1.0);
        let session_b_ns = map_source_pts_to_session_ns(0, 100_000_000, source_b_ns, 1.0);
        let frame_a = session_ns_to_timecode_frame(session_a_ns, 30);
        let frame_b = session_ns_to_timecode_frame(session_b_ns, 30);
        assert_eq!(frame_a, frame_b);
    }

    #[test]
    fn fitted_clock_mapping_bounds_two_hour_frame_drift() {
        let mut estimator = ClockDriftEstimator::default();
        for second in (0..=7_200_u64).step_by(2) {
            let source_ns = second * 1_000_000_000;
            let session_ns = (source_ns as f64 * 1.000_180).round() as u64;
            estimator.observe(source_ns, session_ns);
        }
        let estimate = estimator.estimate().expect("two hour fit should exist");
        let source_end_ns = 7_200_000_000_000_u64;
        let mapped = map_source_pts_to_session_ns(0, 0, source_end_ns, estimate.scale);
        let naive = session_ns_to_timecode_frame(source_end_ns, 30);
        let corrected = session_ns_to_timecode_frame(mapped, 30);
        let expected =
            session_ns_to_timecode_frame((source_end_ns as f64 * 1.000_180).round() as u64, 30);
        assert_eq!(corrected, expected);
        assert_ne!(
            naive, corrected,
            "synthetic 180 ppm skew should accumulate frames"
        );
    }

    #[test]
    fn native_start_frame_places_late_capture_on_session_timeline() {
        // scrcpy's first frame arrived 2.9 s into the take, with a 150 ms offset.
        assert_eq!(super::native_start_frame(2_900_000_000, 150), 92);
        // Offsets that would move before take start clamp to 00:00:00:00.
        assert_eq!(super::native_start_frame(100_000_000, -500), 0);
        assert_eq!(super::native_start_frame(-50_000_000, 0), 0);
    }

    #[test]
    fn drift_fit_spans_whole_long_take_despite_bounded_memory() {
        // 3 h at one sample per 30 fps frame; arrival jitter of up to ±4 ms.
        let drift_ppm = 60.0;
        let mut estimator = ClockDriftEstimator::default();
        let mut jitter_state = 12345_u64;
        let frame_ns = 33_333_333_u64;
        for frame in 0..(3 * 3600 * 30_u64) {
            jitter_state = jitter_state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let jitter = (jitter_state >> 33) % 8_000_000;
            let source_ns = frame * frame_ns;
            let session_ns = (source_ns as f64 * (1.0 + drift_ppm / 1e6)) as u64 + jitter;
            estimator.observe(source_ns, session_ns);
        }
        assert!(estimator.samples.len() <= super::DRIFT_MAX_SAMPLES);
        let first = estimator.samples.first().unwrap().0;
        let last = estimator.samples.last().unwrap().0;
        assert_eq!(first, 0, "the fit must keep the take's first sample");
        assert!(
            last > 10_000_000_000_000,
            "the fit must reach the take's end"
        );
        let estimate = estimator.estimate().unwrap();
        assert!(
            (estimate.drift_ppm - drift_ppm).abs() < 0.5,
            "drift {} ppm",
            estimate.drift_ppm
        );
        // Residual (post-fit) error over 3 h stays well under one 30 fps frame.
        let end_ns = 3 * 3600 * 1_000_000_000_u64;
        let predicted = map_source_pts_to_session_ns(0, 0, end_ns, estimate.scale);
        let truth = (end_ns as f64 * (1.0 + drift_ppm / 1e6)) as u64;
        assert!(predicted.abs_diff(truth) < frame_ns / 2);
    }

    #[test]
    fn drift_estimator_ignores_pts_resets() {
        let mut estimator = ClockDriftEstimator::default();
        for second in 0..=20_u64 {
            estimator.observe(second * 1_000_000_000, second * 1_000_000_000);
        }
        let before = estimator.estimate().unwrap();
        estimator.observe(0, 21_000_000_000);
        let after = estimator.estimate().unwrap();
        assert_eq!(before.sample_count, after.sample_count);
        assert!(after.drift_ppm.abs() < 0.01);
    }

    #[test]
    fn native_remux_writes_session_tmcd_and_keeps_every_frame() {
        use gstreamer as gst;
        use gstreamer::prelude::*;
        gst::init().unwrap();
        let has = |name| gst::ElementFactory::find(name).is_some();
        let Some(encoder) = ["x264enc", "openh264enc", "vah264enc"]
            .into_iter()
            .find(|name| has(name))
        else {
            eprintln!("skipping: no H.264 encoder");
            return;
        };
        let directory = std::env::temp_dir().join(format!(
            "video-recorder-remux-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&directory).unwrap();
        let input = directory.join("native.mkv");
        let output = directory.join("native.mov");
        let pipeline = gst::parse::launch(&format!(
            "videotestsrc num-buffers=45 ! video/x-raw,width=64,height=64,framerate=30/1 ! {encoder} ! h264parse ! matroskamux ! filesink location=\"{}\"",
            input.display()
        ))
        .unwrap();
        pipeline.set_state(gst::State::Playing).unwrap();
        let bus = pipeline.bus().unwrap();
        let message = bus
            .timed_pop_filtered(
                gst::ClockTime::from_seconds(20),
                &[gst::MessageType::Eos, gst::MessageType::Error],
            )
            .unwrap();
        assert_eq!(message.type_(), gst::MessageType::Eos);
        pipeline.set_state(gst::State::Null).unwrap();

        // Native capture began 2.9 s into the take with +150 ms offset -> frame 92.
        let start_frame = super::native_start_frame(2_900_000_000, 150);
        let hold_last_frame_until_ns = 2_000_000_000;
        let result = super::remux_native_to_timecoded_mov(
            &input,
            &output,
            start_frame,
            Some(1.0001),
            Some(hold_last_frame_until_ns),
        )
        .unwrap();
        assert_eq!(result.frames, 45);
        assert_eq!(result.start_frame, 92);
        assert_eq!(result.end_frame, 92 + 44);
        assert!(
            result.duration_ns >= hold_last_frame_until_ns,
            "the final MOV sample should hold through the target take end"
        );

        // Re-read the MOV: frames intact and a timecode track present.
        let tags = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let frames = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
        let remuxed_end_ns = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
        let read = gst::parse::launch(&format!(
            "filesrc location=\"{}\" ! qtdemux name=demux demux.video_0 ! fakesink name=sink sync=false",
            output.display()
        ))
        .unwrap()
        .downcast::<gst::Pipeline>()
        .unwrap();
        let sink_pad = read.by_name("sink").unwrap().static_pad("sink").unwrap();
        let counter = frames.clone();
        let end_time = remuxed_end_ns.clone();
        let tag_store = tags.clone();
        sink_pad.add_probe(
            gst::PadProbeType::BUFFER | gst::PadProbeType::EVENT_DOWNSTREAM,
            move |_, info| {
                if let Some(buffer) = info.buffer() {
                    counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    if let (Some(pts), Some(duration)) = (buffer.pts(), buffer.duration()) {
                        end_time.fetch_max(
                            pts.nseconds().saturating_add(duration.nseconds()),
                            std::sync::atomic::Ordering::SeqCst,
                        );
                    }
                } else if let Some(event) = info.event()
                    && let gst::EventView::Tag(tag) = event.view()
                {
                    tag_store.lock().unwrap().push(tag.tag().to_string());
                }
                gst::PadProbeReturn::Ok
            },
        );
        read.set_state(gst::State::Playing).unwrap();
        let message = read
            .bus()
            .unwrap()
            .timed_pop_filtered(
                gst::ClockTime::from_seconds(20),
                &[gst::MessageType::Eos, gst::MessageType::Error],
            )
            .unwrap();
        assert_eq!(message.type_(), gst::MessageType::Eos);
        read.set_state(gst::State::Null).unwrap();
        assert_eq!(frames.load(std::sync::atomic::Ordering::SeqCst), 45);
        assert!(
            remuxed_end_ns.load(std::sync::atomic::Ordering::SeqCst) >= hold_last_frame_until_ns,
            "the MOV's final demuxed sample duration should reach the target take end"
        );
        let decoded_pts = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let pts_copy = decoded_pts.clone();
        let last_frame = gst::parse::launch(&format!(
            "filesrc location=\"{}\" ! qtdemux name=demux demux.video_0 ! h264parse ! avdec_h264 ! fakesink name=sink sync=false",
            output.display()
        ))
        .unwrap()
        .downcast::<gst::Pipeline>()
        .unwrap();
        let last_frame_pad = last_frame
            .by_name("sink")
            .unwrap()
            .static_pad("sink")
            .unwrap();
        last_frame_pad.add_probe(gst::PadProbeType::BUFFER, move |_, info| {
            if let Some(pts) = info.buffer().and_then(|buffer| buffer.pts())
                && let Ok(mut decoded_pts) = pts_copy.lock()
            {
                decoded_pts.push(pts.nseconds());
            }
            gst::PadProbeReturn::Ok
        });
        last_frame.set_state(gst::State::Playing).unwrap();
        let decode_message = last_frame
            .bus()
            .unwrap()
            .timed_pop_filtered(
                gst::ClockTime::from_seconds(20),
                &[gst::MessageType::Eos, gst::MessageType::Error],
            )
            .unwrap();
        assert_eq!(decode_message.type_(), gst::MessageType::Eos);
        last_frame.set_state(gst::State::Null).unwrap();
        let decoded_pts = decoded_pts.lock().unwrap();
        assert_eq!(decoded_pts.len(), 45);
        assert!(decoded_pts[44] > decoded_pts[43]);
        assert!(
            decoded_pts[44] + 1_000_000_000 >= hold_last_frame_until_ns,
            "last decoded frame must have a timestamp covering the requested tail"
        );
        let bytes = std::fs::read(&output).unwrap();
        assert!(
            bytes.windows(4).any(|window| window == b"tmcd"),
            "MOV must contain a tmcd timecode track"
        );
        // tmcd sample: big-endian frame number of the first frame.
        let _ = tags;
        let _ = std::fs::remove_dir_all(&directory);
    }

    /// Opt-in check on a real native scrcpy capture:
    /// `REMUX_IN=take.mkv REMUX_OUT=/tmp/x.mov REMUX_START_FRAME=92 cargo test real_native_remux -- --ignored`
    #[test]
    #[ignore]
    fn real_native_remux() {
        gstreamer::init().unwrap();
        let input = std::env::var("REMUX_IN").expect("set REMUX_IN");
        let output = std::env::var("REMUX_OUT").expect("set REMUX_OUT");
        let start = std::env::var("REMUX_START_FRAME")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(0);
        let result = super::remux_native_to_timecoded_mov(
            std::path::Path::new(&input),
            std::path::Path::new(&output),
            start,
            None,
            None,
        )
        .unwrap();
        eprintln!(
            "frames={} start_frame={} end_frame={}",
            result.frames, result.start_frame, result.end_frame
        );
    }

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
    fn scrcpy_pipeline_exposes_decoded_preview_and_compressed_source_tee() {
        let description = scrcpy::pipeline_description(42);
        let recording_tee = description.find("tee name=recording_tee").unwrap();
        let decoder = description.find("decodebin name=scrcpy_decodebin").unwrap();
        let capture_tee = description.find("tee name=capture_tee").unwrap();
        assert!(recording_tee < decoder);
        assert!(decoder < capture_tee);
        assert!(description.contains("tee name=recording_tee recording_tee. ! queue ! decodebin"));
        assert!(description.contains("queue max-size-time=1000000000"));
        assert!(!description.contains("imagefreeze"));
        assert!(!description.contains("max-size-time=200000000"));
        assert!(description.contains("scrcpy_demux.video_0"));
    }

    #[test]
    fn scrcpy_pipeline_parses_with_encoded_recording_branch() {
        gstreamer::init().expect("GStreamer should initialize for pipeline test");
        assert!(gstreamer::parse::launch(&scrcpy::pipeline_description(42)).is_ok());
    }
}
