use std::{
    fs::{self, File},
    io,
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        mpsc::{self, Receiver},
    },
    time::Duration,
};

use crate::actions::recovery::{RecordingFile, RecordingManifest, manifest_path, write_manifest};

use gstreamer as gst;
use gstreamer::prelude::*;

pub struct Source {
    pub key: String,
    pub file_stem: Option<String>,
    pub pipeline: gst::Pipeline,
    pub tee: gst::Element,
    pub is_audio: bool,
    /// The source's normalized placement on the take timeline.
    pub timeline_offset_ms: i64,
    /// Frame rate used for the source's MOV SMPTE timecode track, if supported.
    pub timecode_fps: Option<gst::Fraction>,
    /// Codec stream available at the source tee; may differ from output container codec.
    pub recording_video_format: Option<crate::sources::gstreamer::RecordingVideoFormat>,
    /// Native recorder configuration used for Android display capture.
    pub native_scrcpy: Option<crate::sources::scrcpy::Config>,
}

pub struct Session {
    branches: Vec<RecordingBranch>,
    native_recordings: Vec<NativeRecordingFile>,
    files: Vec<PathBuf>,
    source_keys: Vec<String>,
    started: std::time::Instant,
    manifest_path: PathBuf,
    manifest: RecordingManifest,
    manifest_timecode_ranges: Vec<(
        String,
        gst::Fraction,
        Arc<Mutex<crate::sources::gstreamer::TimecodeRange>>,
    )>,
}

struct NativeRecordingFile {
    source_key: String,
    recording: crate::sources::scrcpy::NativeRecording,
    timeline_offset_ms: i64,
    /// Monotonic instant paired with the session clock's take-start running time.
    session_start: std::time::Instant,
    timecode_range: Arc<Mutex<crate::sources::gstreamer::TimecodeRange>>,
    /// Drift probe on the preview stream (same phone clock as the native file).
    drift_probe: Option<(gst::Pad, gst::PadProbeId)>,
    /// Take duration, paired with `session_start` on the shared host clock.
    session_end: std::time::Instant,
}

struct RecordingBranch {
    source_key: String,
    pipeline: gst::Pipeline,
    bin: gst::Bin,
    tee: gst::Element,
    tee_pad: gst::Pad,
    tee_pad_detached: bool,
    eos: Receiver<()>,
    eos_sent: bool,
    eos_received: bool,
}

struct TimecodeProbeConfig {
    fps: gst::Fraction,
    clock: gst::Clock,
    base_time: gst::ClockTime,
    recording_start_running_ns: u64,
    configured_offset_ms: i64,
    timecode_start_frame: u64,
    range: Arc<Mutex<crate::sources::gstreamer::TimecodeRange>>,
}

impl Session {
    pub fn files(&self) -> &[PathBuf] {
        &self.files
    }

    pub fn manifest(&self) -> &RecordingManifest {
        &self.manifest
    }

    pub fn check_health(&mut self) -> Vec<(String, String)> {
        let mut failures = Vec::new();
        for branch in &self.branches {
            if let Some(message) = branch
                .pipeline
                .bus()
                .and_then(|bus| bus.pop_filtered(&[gst::MessageType::Error]))
            {
                let detail = match message.view() {
                    gst::MessageView::Error(error) => error.error().to_string(),
                    _ => "GStreamer source pipeline failed".into(),
                };
                failures.push((branch.source_key.clone(), detail));
            }
        }
        for native in &mut self.native_recordings {
            if let Err(error) = native.recording.check() {
                failures.push((native.source_key.clone(), error));
            }
        }
        failures
    }

    pub fn has_active_sources(&self) -> bool {
        !self.source_keys.is_empty()
    }

    pub fn finish_source(&mut self, source_key: &str, error: Option<String>) -> Result<(), String> {
        if let Some(index) = self
            .branches
            .iter()
            .position(|branch| branch.source_key == source_key)
        {
            let branch = self.branches.remove(index);
            if let Err(finalize_error) = finish_branch(branch, Duration::from_secs(3)) {
                log::warn!(
                    "Could not cleanly finalize failed source '{source_key}': {finalize_error}"
                );
                let combined = error.map_or(finalize_error.clone(), |source_error| {
                    format!("{source_error}; {finalize_error}")
                });
                self.set_file_status(source_key, "finalization_failed", Some(combined))?;
                self.capture_timecode_range(source_key);
                self.manifest.status = "partial".into();
                write_manifest(&self.manifest_path, &self.manifest)?;
                self.source_keys.retain(|key| key != source_key);
                return Ok(());
            }
        }
        if let Some(index) = self
            .native_recordings
            .iter()
            .position(|recording| recording.source_key == source_key)
        {
            let mut native = self.native_recordings.remove(index);
            native.session_end = std::time::Instant::now();
            let finish_result = native.recording.finish();
            self.finalize_native_timecode(&mut native);
            if let Err(finalize_error) = finish_result {
                log::warn!(
                    "Could not cleanly finalize native scrcpy recording for '{source_key}': {finalize_error}"
                );
                let combined = error.map_or(finalize_error.clone(), |source_error| {
                    format!("{source_error}; {finalize_error}")
                });
                self.set_file_status(source_key, "finalization_failed", Some(combined))?;
                self.manifest.status = "partial".into();
                write_manifest(&self.manifest_path, &self.manifest)?;
                self.source_keys.retain(|key| key != source_key);
                return Ok(());
            }
        }
        if !self.source_keys.iter().any(|key| key == source_key) {
            return Ok(());
        }
        self.set_file_status(
            source_key,
            if error.is_some() {
                "source_failed"
            } else {
                "clean"
            },
            error,
        )?;
        self.capture_timecode_range(source_key);
        self.manifest.status = "partial".into();
        write_manifest(&self.manifest_path, &self.manifest)?;
        self.source_keys.retain(|key| key != source_key);
        Ok(())
    }

    fn set_file_status(
        &mut self,
        source_key: &str,
        status: &str,
        error: Option<String>,
    ) -> Result<(), String> {
        let Some(file) = self
            .manifest
            .files
            .iter_mut()
            .find(|file| file.source_key == source_key)
        else {
            return Err(format!("No recording file found for source '{source_key}'"));
        };
        file.status = status.into();
        file.error = error;
        write_manifest(&self.manifest_path, &self.manifest)
    }

    /// Places a finished native scrcpy MKV on the session timeline: its PTS 0 is
    /// the observed capture-start instant. The MKV is stream-copied into a MOV
    /// with a `tmcd` track (what Resolve reads) and drift-corrected timestamps.
    /// The original MKV is kept untouched.
    fn finalize_native_timecode(&mut self, native: &mut NativeRecordingFile) {
        if let Some((pad, probe)) = native.drift_probe.take() {
            pad.remove_probe(probe);
        }
        let (capture_start, observed) = native.recording.capture_start();
        let capture_after_start_ns = if capture_start >= native.session_start {
            capture_start
                .duration_since(native.session_start)
                .as_nanos() as i128
        } else {
            -(native
                .session_start
                .duration_since(capture_start)
                .as_nanos() as i128)
        };
        let take_end_ns = native
            .session_end
            .saturating_duration_since(native.session_start)
            .as_nanos()
            .min(u64::MAX as u128) as u64;
        let target_duration_ns = i128::from(take_end_ns)
            .saturating_sub(capture_after_start_ns)
            .max(0)
            .min(u64::MAX as i128) as u64;
        let start_frame = crate::sources::gstreamer::native_start_frame(
            capture_after_start_ns,
            native.timeline_offset_ms,
        );
        let (drift_ppm, scale, residual, samples) = native
            .timecode_range
            .lock()
            .map(|range| {
                (
                    range.drift_ppm,
                    range.drift_scale,
                    range.max_sync_residual_ns,
                    range.drift_sample_count,
                )
            })
            .unwrap_or_default();
        log::info!(
            "Native scrcpy '{}' first frame at +{:.3}s after take start ({}), offset {} ms, start frame {start_frame}, target MOV duration {:.3}s, phone clock drift {:?} ppm",
            native.source_key,
            capture_after_start_ns as f64 / 1e9,
            if observed {
                "observed server marker"
            } else {
                "process launch fallback"
            },
            native.timeline_offset_ms,
            target_duration_ns as f64 / 1e9,
            drift_ppm
        );
        let source = native.recording.path().to_path_buf();
        let timecoded = source.with_extension("mov");
        let remux = if native.recording.codec() != "h264" {
            Err(format!(
                "Timecoded MOV remux supports H.264 only (scrcpy used {})",
                native.recording.codec()
            ))
        } else if timecoded.exists() {
            Err(format!(
                "Refusing to overwrite existing '{}'",
                timecoded.display()
            ))
        } else {
            crate::sources::gstreamer::remux_native_to_timecoded_mov(
                &source,
                &timecoded,
                start_frame,
                scale,
                Some(target_duration_ns),
            )
        };
        let Some(file) = self
            .manifest
            .files
            .iter_mut()
            .find(|file| file.source_key == native.source_key)
        else {
            return;
        };
        file.timecode_rate = Some("30/1".into());
        file.drift_ppm = drift_ppm;
        file.max_sync_residual_ns = residual;
        file.drift_sample_count = samples;
        file.timecode_basis = Some(
            if observed {
                "native_capture_start_marker_plus_phone_clock_fit"
            } else {
                "native_process_launch_estimate"
            }
            .into(),
        );
        match remux {
            Ok(result) => {
                log::info!(
                    "Wrote timecoded native MOV '{}' ({} frames, duration {:.3}s)",
                    timecoded.display(),
                    result.frames,
                    result.duration_ns as f64 / 1e9
                );
                file.timecode_start =
                    Some(format_smpte(result.start_frame, gst::Fraction::new(30, 1)));
                file.timecode_end = Some(format_smpte(result.end_frame, gst::Fraction::new(30, 1)));
                file.timecoded = Some(timecoded.clone());
                file.timecode_error = None;
                self.files.push(timecoded);
            }
            Err(error) => {
                log::warn!(
                    "Could not write timecoded MOV for '{}': {error}",
                    native.source_key
                );
                if timecoded.exists() && !self.files.contains(&timecoded) {
                    let _ = fs::remove_file(&timecoded);
                }
                file.timecode_start = Some(format_smpte(start_frame, gst::Fraction::new(30, 1)));
                file.timecode_error = Some(error);
            }
        }
    }

    fn capture_timecode_range(&mut self, source_key: &str) {
        for (key, _fps, range) in &self.manifest_timecode_ranges {
            if key != source_key {
                continue;
            }
            let Ok(range) = range.lock() else {
                return;
            };
            let (Some(start), Some(end_exclusive)) = (range.start_frame, range.end_frame_exclusive)
            else {
                return;
            };
            if let Some(file) = self
                .manifest
                .files
                .iter_mut()
                .find(|file| file.source_key == source_key)
            {
                file.timecode_start = Some(format_smpte(start, gst::Fraction::new(30, 1)));
                file.timecode_end = Some(format_smpte(
                    end_exclusive.saturating_sub(1),
                    gst::Fraction::new(30, 1),
                ));
                file.timecode_rate = Some("30/1".into());
                file.timecode_basis = Some("shared_session_clock_mapped_source_pts".into());
                file.drift_ppm = range.drift_ppm;
                file.max_sync_residual_ns = range.max_sync_residual_ns;
                file.drift_sample_count = range.drift_sample_count;
            }
            return;
        }
    }
}

pub fn default_output_directory() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
        .join("Videos")
        .join("VideoRecorder")
}

fn timestamp_name() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    format!(
        "session_{}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    )
}

pub fn expand_source_mask(mask: &str, source: &str, take: u64, date: &str, time: &str) -> String {
    let datetime = format!("{date}_{time}");
    let mut expanded = mask
        .replace("$datetime", &datetime)
        .replace("$date", date)
        .replace("$time", time)
        .replace("$take", &take.to_string())
        .replace("$source", &safe_name(source));
    expanded = expanded.trim_matches('/').to_string();
    if expanded.is_empty() {
        safe_name(source)
    } else {
        expanded
    }
}

fn safe_mask_path(mask: &str) -> PathBuf {
    let mut path = PathBuf::new();
    for component in mask.split('/') {
        if component.is_empty() || component == "." || component == ".." {
            continue;
        }
        path.push(safe_name(component));
    }
    if path.as_os_str().is_empty() {
        PathBuf::from("source")
    } else {
        path
    }
}

fn masked_output_path(directory: &Path, stem: &Path, suffix: &str) -> PathBuf {
    let file_name = stem
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("source");
    let parent = stem.parent().unwrap_or_else(|| Path::new(""));
    directory.join(parent).join(format!("{file_name}.{suffix}"))
}

pub fn current_datetime_tokens() -> (String, String) {
    let now = unsafe { libc::time(std::ptr::null_mut()) };
    let mut value = std::mem::MaybeUninit::<libc::tm>::zeroed();
    let value = unsafe { libc::gmtime_r(&now, value.as_mut_ptr()) };
    if value.is_null() {
        return ("1970-01-01".into(), "00_00_00".into());
    }
    let value = unsafe { value.read() };
    (
        format!(
            "{:04}-{:02}-{:02}",
            value.tm_year + 1900,
            value.tm_mon + 1,
            value.tm_mday
        ),
        format!(
            "{:02}_{:02}_{:02}",
            value.tm_hour, value.tm_min, value.tm_sec
        ),
    )
}

fn safe_name(value: &str) -> String {
    let out = value
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || character == '_' || character == '-' {
                character
            } else {
                '_'
            }
        })
        .collect::<String>();
    let out = out.trim_matches('_');
    if out.is_empty() {
        "source".into()
    } else {
        out.into()
    }
}

fn format_smpte(frame_index: u64, fps: gst::Fraction) -> String {
    let nominal_fps = ((fps.numer() + fps.denom() / 2) / fps.denom()).max(1) as u64;
    let frames_per_day = nominal_fps * 24 * 60 * 60;
    let frames = frame_index % frames_per_day;
    let hours = frames / (nominal_fps * 60 * 60);
    let minutes = (frames / (nominal_fps * 60)) % 60;
    let seconds = (frames / nominal_fps) % 60;
    let frame = frames % nominal_fps;
    format!("{hours:02}:{minutes:02}:{seconds:02}:{frame:02}")
}

fn storage_free(path: &Path) -> io::Result<u64> {
    let existing = path.ancestors().find(|path| path.exists()).unwrap_or(path);
    let cpath = std::ffi::CString::new(existing.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid path"))?;
    let mut stat = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    if unsafe { libc::statvfs(cpath.as_ptr(), stat.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let stat = unsafe { stat.assume_init() };
    Ok(stat.f_bavail as u64 * stat.f_frsize as u64)
}

fn attach_recording_branch(
    pipeline: &gst::Pipeline,
    tee: &gst::Element,
    description: &str,
    robust_mov: bool,
    source_key: &str,
    timecode: Option<TimecodeProbeConfig>,
) -> Result<RecordingBranch, String> {
    log::debug!("Adding recording branch: {description}");
    let branch = gst::parse::bin_from_description(description, true).map_err(|error| {
        log::error!("Could not parse recording branch: {error}");
        error.to_string()
    })?;
    if robust_mov {
        let mux = branch
            .by_name("record_mux")
            .ok_or_else(|| "Robust MOV branch has no record_mux element".to_string())?;
        for property in [
            "reserved-max-duration",
            "reserved-moov-update-period",
            "reserved-bytes-per-sec",
        ] {
            if mux.find_property(property).is_none() {
                return Err(format!(
                    "Installed qtmux does not support required robust-MOV property '{property}'"
                ));
            }
        }
        mux.set_property(
            "reserved-max-duration",
            gst::ClockTime::from_seconds(60 * 60).nseconds(),
        );
        mux.set_property(
            "reserved-moov-update-period",
            gst::ClockTime::from_seconds(5).nseconds(),
        );
        mux.set_property("reserved-bytes-per-sec", 550u32);
        if mux.find_property("start-time-selection").is_some() {
            mux.set_property_from_str("start-time-selection", "zero");
        }
        if mux.find_property("force-create-timecode-trak").is_some() {
            mux.set_property("force-create-timecode-trak", true);
        }
    }
    if let Some(timecode) = timecode {
        let mux = branch
            .by_name("record_mux")
            .ok_or_else(|| "Timecoded MOV branch has no qtmux".to_string())?;
        let video_pad = mux
            .static_pad("video_0")
            .ok_or_else(|| "Timecoded MOV qtmux has no video pad".to_string())?;
        crate::sources::gstreamer::attach_timecode_probe(
            &video_pad,
            timecode.fps,
            timecode.clock,
            timecode.base_time,
            timecode.recording_start_running_ns,
            timecode.configured_offset_ms,
            timecode.timecode_start_frame,
            timecode.range,
        )?;
    }
    pipeline.add(&branch).map_err(|error| {
        log::error!("Could not add recording branch to pipeline: {error}");
        error.to_string()
    })?;
    let src = tee
        .request_pad_simple("src_%u")
        .ok_or_else(|| "No tee pad available".to_string())?;
    let bin_sink = branch
        .static_pad("sink")
        .ok_or_else(|| "Recording branch has no sink pad".to_string())?;
    src.link(&bin_sink).map_err(|error| {
        log::error!("Could not link tee pad to recording branch: {error:?}");
        format!("Could not link recording branch: {error:?}")
    })?;
    branch.sync_state_with_parent().map_err(|error| {
        log::error!("Could not synchronize recording branch state: {error}");
        error.to_string()
    })?;
    log::info!(
        "Recording branch attached for '{}' (tee='{}', pad='{}', peer='{}', caps={:?}, pipeline state={:?})",
        source_key,
        tee.name(),
        src.name(),
        bin_sink.name(),
        tee.static_pad("sink").and_then(|pad| pad.current_caps()),
        pipeline.current_state()
    );
    let sink = branch
        .by_name("record_sink")
        .ok_or_else(|| "Recording branch has no record_sink element".to_string())?;
    let sink_pad = sink
        .static_pad("sink")
        .ok_or_else(|| "Recording sink has no sink pad".to_string())?;
    let (eos_tx, eos_rx) = mpsc::channel();
    sink_pad.add_probe(gst::PadProbeType::EVENT_DOWNSTREAM, move |_, info| {
        if info
            .event()
            .is_some_and(|event| event.type_() == gst::EventType::Eos)
        {
            let _ = eos_tx.send(());
        }
        gst::PadProbeReturn::Ok
    });
    Ok(RecordingBranch {
        source_key: source_key.to_string(),
        pipeline: pipeline.clone(),
        bin: branch,
        tee: tee.clone(),
        tee_pad: src,
        tee_pad_detached: false,
        eos: eos_rx,
        eos_sent: false,
        eos_received: false,
    })
}

fn remove_recording_branch(mut branch: RecordingBranch) -> Result<(), (RecordingBranch, String)> {
    let source_key = branch.source_key.clone();
    let pad_name = branch.tee_pad.name();
    log::info!(
        "Detaching recording branch for '{}' (pad='{}', source pipeline state={:?})",
        source_key,
        pad_name,
        branch.pipeline.current_state()
    );
    if !branch.tee_pad_detached {
        let Some(idle_probe) = branch
            .tee_pad
            .add_probe(gst::PadProbeType::IDLE, |_, _| gst::PadProbeReturn::Ok)
        else {
            return Err((
                branch,
                format!(
                    "Could not block recording tee pad '{pad_name}' for '{source_key}' before teardown; branch remains attached"
                ),
            ));
        };
        if branch.tee_pad.is_linked()
            && let Some(sink_pad) = branch.bin.static_pad("sink")
            && let Err(error) = branch.tee_pad.unlink(&sink_pad)
        {
            branch.tee_pad.remove_probe(idle_probe);
            return Err((
                branch,
                format!("Could not unlink recording tee pad '{pad_name}': {error:?}"),
            ));
        }
        branch.tee.release_request_pad(&branch.tee_pad);
        branch.tee_pad.remove_probe(idle_probe);
        branch.tee_pad_detached = true;
    }
    if let Err(error) = branch.bin.set_state(gst::State::Null) {
        return Err((
            branch,
            format!("Could not stop detached recording branch: {error}"),
        ));
    }
    let _ = branch.bin.state(gst::ClockTime::from_seconds(5));
    if branch.bin.current_state() != gst::State::Null {
        if let Err(error) = branch.bin.set_state(gst::State::Null) {
            return Err((
                branch,
                format!("Could not finish stopping detached recording branch: {error}"),
            ));
        }
    }
    let (state_result, state, pending) = branch.bin.state(gst::ClockTime::from_seconds(10));
    if state_result.is_err() || state != gst::State::Null {
        return Err((
            branch,
            format!(
                "Detached recording branch did not reach NULL (state {state:?}, pending {pending:?})"
            ),
        ));
    }
    log::info!(
        "Recording branch detached for '{}' (pad='{}'); source pipeline remains {:?}",
        source_key,
        pad_name,
        branch.pipeline.current_state()
    );
    if let Err(error) = branch.pipeline.remove(&branch.bin) {
        log::warn!("Could not remove recording branch from pipeline: {error}");
    }
    Ok(())
}

fn detach_recording_tee_pad(branch: &mut RecordingBranch) -> Result<(), String> {
    if branch.tee_pad_detached {
        return Ok(());
    }
    let pad_name = branch.tee_pad.name();
    let idle_probe = branch
        .tee_pad
        .add_probe(gst::PadProbeType::IDLE, |_, _| gst::PadProbeReturn::Ok)
        .ok_or_else(|| format!("Could not block recording tee pad '{pad_name}'"))?;
    if branch.tee_pad.is_linked()
        && let Some(sink_pad) = branch.bin.static_pad("sink")
        && let Err(error) = branch.tee_pad.unlink(&sink_pad)
    {
        branch.tee_pad.remove_probe(idle_probe);
        return Err(format!(
            "Could not unlink recording tee pad '{pad_name}': {error:?}"
        ));
    }
    branch.tee.release_request_pad(&branch.tee_pad);
    branch.tee_pad.remove_probe(idle_probe);
    branch.tee_pad_detached = true;
    Ok(())
}

fn finish_branch(mut branch: RecordingBranch, timeout: Duration) -> Result<(), String> {
    let mut failure = None;
    if !branch.eos_sent {
        if let Err(error) = detach_recording_tee_pad(&mut branch) {
            failure = Some(error);
        } else if branch.bin.send_event(gst::event::Eos::new()) {
            log::debug!("EOS queued for recording branch {}", branch.tee_pad.name());
            branch.eos_sent = true;
        } else {
            failure = Some(format!(
                "Could not send EOS to recording branch {} ({})",
                branch.tee_pad.name(),
                branch.source_key
            ));
        }
    }
    if failure.is_none() && !branch.eos_received {
        if branch.eos.recv_timeout(timeout).is_ok() {
            log::debug!(
                "EOS reached recording filesink on {}",
                branch.tee_pad.name()
            );
            branch.eos_received = true;
        } else {
            failure = Some(format!(
                "Timed out waiting for recording branch {} ({}) to finalize",
                branch.tee_pad.name(),
                branch.source_key
            ));
        }
    }
    if let Err((branch, error)) = remove_recording_branch(branch) {
        let combined = failure.map_or(error.clone(), |failure| format!("{failure}; {error}"));
        std::mem::forget(branch);
        return Err(combined);
    }
    failure.map_or(Ok(()), Err)
}

fn finish_branches(branches: &mut Vec<RecordingBranch>) -> Vec<(String, String)> {
    log::info!(
        "Sending downstream EOS to {} recording branch(es)",
        branches.len()
    );
    let mut failures = Vec::new();
    for branch in branches.iter_mut() {
        if !branch.eos_sent {
            if let Err(error) = detach_recording_tee_pad(branch) {
                failures.push((branch.source_key.clone(), error));
            } else if branch.bin.send_event(gst::event::Eos::new()) {
                branch.eos_sent = true;
                log::debug!(
                    "EOS queued for {} ({})",
                    branch.tee_pad.name(),
                    branch.source_key
                );
            } else {
                failures.push((
                    branch.source_key.clone(),
                    format!("Could not send EOS to {}", branch.tee_pad.name()),
                ));
            }
        }
    }
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    let mut retained = Vec::new();
    for branch in branches.drain(..) {
        let key = branch.source_key.clone();
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        let result = if branch.eos_sent && branch.eos.recv_timeout(remaining).is_ok() {
            Ok(())
        } else {
            Err(format!(
                "Timed out waiting for {} EOS",
                branch.tee_pad.name()
            ))
        };
        let removal = remove_recording_branch(branch);
        if let Err((branch, error)) = removal {
            retained.push(branch);
            if !failures.iter().any(|(failed_key, _)| failed_key == &key) {
                failures.push((key.clone(), error));
            }
        }
        if let Err(error) = result
            && !failures.iter().any(|(failed_key, _)| failed_key == &key)
        {
            failures.push((key, error));
        }
    }
    *branches = retained;
    failures
}

fn recording_branch_description(
    is_audio: bool,
    video_format: Option<crate::sources::gstreamer::RecordingVideoFormat>,
    escaped_path: &str,
) -> Result<String, String> {
    if is_audio {
        Ok(format!(
            "queue ! audioconvert ! audio/x-raw,format=S24LE ! wavenc ! filesink name=record_sink location=\"{escaped_path}\""
        ))
    } else {
        let encoded: String = match video_format {
            Some(crate::sources::gstreamer::RecordingVideoFormat::H264) => {
                "queue ! identity single-segment=true ! h264parse config-interval=-1 ! video/x-h264,stream-format=avc,alignment=au ! qtmux name=record_mux".into()
            }
            Some(crate::sources::gstreamer::RecordingVideoFormat::Jpeg) => {
                "queue ! image/jpeg ! qtmux name=record_mux".into()
            }
            None => "queue ! videoconvert ! video/x-raw,format=I420 ! matroskamux".into(),
        };
        Ok(format!(
            "{encoded} ! filesink name=record_sink location=\"{escaped_path}\""
        ))
    }
}

fn is_qt_mov_source(video_format: Option<crate::sources::gstreamer::RecordingVideoFormat>) -> bool {
    matches!(
        video_format,
        Some(
            crate::sources::gstreamer::RecordingVideoFormat::Jpeg
                | crate::sources::gstreamer::RecordingVideoFormat::H264
        )
    )
}

pub fn start(sources: &[Source], directory: PathBuf) -> Result<Session, String> {
    if sources.is_empty() {
        log::warn!("Recording requested with no active sources");
        return Err("No sources are active".into());
    }
    log::info!(
        "Recording preflight for {} source(s) into '{}'",
        sources.len(),
        directory.display()
    );
    for report in crate::actions::recovery::recover_pending(&directory) {
        log::warn!("{report}");
    }
    let free = storage_free(&directory).map_err(|error| {
        log::error!(
            "Could not check output storage at '{}': {error}",
            directory.display()
        );
        format!("Storage preflight failed: {error}")
    })?;
    log::debug!(
        "Available storage at '{}': {:.2} GiB",
        directory.display(),
        free as f64 / 1024_f64.powi(3)
    );
    if free < 5 * 1024 * 1024 * 1024 {
        return Err(format!(
            "Only {:.1} GiB free; 5 GiB minimum reserve required",
            free as f64 / 1024_f64.powi(3)
        ));
    }
    fs::create_dir_all(&directory).map_err(|error| {
        log::error!(
            "Could not create output directory '{}': {error}",
            directory.display()
        );
        error.to_string()
    })?;
    let probe = directory.join(".write-test");
    File::create(&probe)
        .and_then(|_| fs::remove_file(&probe))
        .map_err(|error| {
            log::error!(
                "Output directory '{}' is not writable: {error}",
                directory.display()
            );
            error.to_string()
        })?;

    let stamp = timestamp_name();
    let session_id = stamp.clone();
    let manifest_file = manifest_path(&directory, &session_id);
    let mut manifest = RecordingManifest {
        version: 3,
        session_id: session_id.clone(),
        status: "recording".into(),
        timeline_origin_offset_ms: 0,
        files: Vec::new(),
    };
    write_manifest(&manifest_file, &manifest)?;
    let reference_pipeline = &sources[0].pipeline;
    let reference_clock = reference_pipeline
        .clock()
        .ok_or_else(|| "Recording source has no shared session clock".to_string())?;
    let reference_base_time = reference_pipeline
        .base_time()
        .ok_or_else(|| "Recording source has no shared session base time".to_string())?;
    // Take start: session timecode 00:00:00:00 for every output. The GStreamer
    // running time and a monotonic Instant are sampled together so native
    // recorders (separate processes) can be placed on the same timeline.
    let session_start_running_ns = reference_clock
        .time()
        .nseconds()
        .saturating_sub(reference_base_time.nseconds());
    let session_start_instant = std::time::Instant::now();
    let mut branches: Vec<RecordingBranch> = Vec::new();
    let mut native_recordings: Vec<NativeRecordingFile> = Vec::new();
    let mut manifest_timecode_ranges = Vec::new();
    let mut files = Vec::new();
    let planned_files = sources
        .iter()
        .enumerate()
        .map(|(index, source)| {
            let suffix = if source.is_audio {
                "wav"
            } else if source.native_scrcpy.is_some() {
                "mkv"
            } else if is_qt_mov_source(source.recording_video_format) {
                "mov"
            } else {
                "mkv"
            };
            let stem = source
                .file_stem
                .as_ref()
                .map(|stem| safe_mask_path(stem))
                .unwrap_or_else(|| {
                    PathBuf::from(format!(
                        "{stamp}_{:02}_{}",
                        index + 1,
                        safe_name(&source.key)
                    ))
                });
            masked_output_path(&directory, &stem, suffix)
        })
        .collect::<Vec<_>>();
    let unique_files = planned_files
        .iter()
        .collect::<std::collections::HashSet<_>>();
    if unique_files.len() != planned_files.len() {
        return Err("Filename masks produce the same output path for multiple sources".into());
    }
    for file in &planned_files {
        let parent = file
            .parent()
            .ok_or_else(|| format!("Output mask has no parent directory: {}", file.display()))?;
        fs::create_dir_all(parent).map_err(|error| {
            format!(
                "Could not create output folder '{}': {error}",
                parent.display()
            )
        })?;
    }
    for (source, file) in sources.iter().zip(planned_files) {
        log::info!(
            "Planned recording output for source '{}' (key='{}'): {}",
            source.key,
            source.key,
            file.display()
        );
        let escaped = file
            .to_string_lossy()
            .replace('\\', "\\\\")
            .replace('"', "\\\"");
        let is_qt_mov = is_qt_mov_source(source.recording_video_format);
        let timecode_range = Arc::new(Mutex::new(
            crate::sources::gstreamer::TimecodeRange::default(),
        ));
        manifest.files.push(RecordingFile {
            source_key: source.key.clone(),
            original: file.clone(),
            recovery: None,
            recovered: None,
            status: "recording".into(),
            error: None,
            source_offset_ms: source.timeline_offset_ms,
            timeline_offset_ms: source.timeline_offset_ms,
            timecode_start: None,
            timecode_end: None,
            timecode_rate: None,
            timecode_basis: None,
            drift_ppm: None,
            max_sync_residual_ns: None,
            drift_sample_count: 0,
            timecode_error: None,
            timecoded: None,
        });
        write_manifest(&manifest_file, &manifest)?;
        if file.exists() {
            for native in &mut native_recordings {
                let _ = native.recording.finish();
            }
            for branch in branches {
                if let Err((branch, error)) = remove_recording_branch(branch) {
                    log::error!("Could not remove preflight recording branch: {error}");
                    std::mem::forget(branch);
                }
            }
            return Err(format!(
                "Refusing to overwrite existing recording '{}'",
                file.display()
            ));
        }
        if let Some(config) = &source.native_scrcpy {
            match crate::sources::scrcpy::start_native_recording(config, file.clone()) {
                Ok(recording) => {
                    // The live preview stream shares the phone clock with the
                    // native recorder; use it to measure phone-vs-host drift.
                    let drift_probe = source
                        .pipeline
                        .by_name("recording_tee")
                        .and_then(|tee| tee.static_pad("sink"))
                        .and_then(|pad| {
                            let base_time = source.pipeline.base_time()?;
                            crate::sources::gstreamer::attach_drift_probe(
                                &pad,
                                reference_clock.clone(),
                                base_time,
                                timecode_range.clone(),
                            )
                            .map(|probe| (pad, probe))
                        });
                    if drift_probe.is_none() {
                        log::warn!(
                            "No preview stream to measure phone clock drift for '{}'",
                            source.key
                        );
                    }
                    native_recordings.push(NativeRecordingFile {
                        source_key: source.key.clone(),
                        recording,
                        timeline_offset_ms: source.timeline_offset_ms,
                        session_start: session_start_instant,
                        timecode_range,
                        drift_probe,
                        session_end: session_start_instant,
                    });
                    if let Some(entry) = manifest.files.last_mut() {
                        entry.timecode_rate = Some("30/1".into());
                    }
                    files.push(file);
                    continue;
                }
                Err(error) => {
                    for native in &mut native_recordings {
                        let _ = native.recording.finish();
                    }
                    for branch in branches {
                        if let Err((branch, error)) = remove_recording_branch(branch) {
                            log::error!("Could not remove preflight recording branch: {error}");
                            std::mem::forget(branch);
                        }
                    }
                    return Err(error);
                }
            }
        }
        let branch = match recording_branch_description(
            source.is_audio,
            source.recording_video_format,
            &escaped,
        ) {
            Ok(branch) => branch,
            Err(error) => {
                for recording_branch in branches {
                    if let Err((branch, error)) = remove_recording_branch(recording_branch) {
                        log::error!("Could not remove preflight recording branch: {error}");
                        std::mem::forget(branch);
                    }
                }
                return Err(error);
            }
        };
        let record_tee = match source.recording_video_format {
            Some(_) => source
                .pipeline
                .by_name("recording_tee")
                .ok_or_else(|| "Compressed recording tee is missing".to_string())?,
            None => source.tee.clone(),
        };
        if is_qt_mov && !gst::ElementFactory::find("qtmux").is_some() {
            for recording_branch in branches {
                if let Err((branch, error)) = remove_recording_branch(recording_branch) {
                    log::error!("Could not remove preflight recording branch: {error}");
                    std::mem::forget(branch);
                }
            }
            return Err("GStreamer qtmux is unavailable; cannot record MJPEG MOV".into());
        }
        let timecode = if is_qt_mov {
            let fps = source.timecode_fps.ok_or_else(|| {
                format!(
                    "MOV source '{}' is missing its frame rate for timecode metadata",
                    source.key
                )
            })?;
            let base_time = source
                .pipeline
                .base_time()
                .ok_or_else(|| "MOV source has no session base time".to_string())?;
            Some(TimecodeProbeConfig {
                fps,
                clock: reference_clock.clone(),
                base_time,
                recording_start_running_ns: session_start_running_ns,
                configured_offset_ms: source.timeline_offset_ms,
                timecode_start_frame: 0,
                range: timecode_range.clone(),
            })
        } else {
            None
        };
        let recording_branch = attach_recording_branch(
            &source.pipeline,
            &record_tee,
            &branch,
            is_qt_mov,
            &source.key,
            timecode,
        );
        match recording_branch {
            Ok(recording_branch) => {
                if is_qt_mov {
                    let Some(fps) = source.timecode_fps else {
                        unreachable!("timecode FPS was validated before branch attachment");
                    };
                    manifest_timecode_ranges.push((source.key.clone(), fps, timecode_range));
                }
                branches.push(recording_branch)
            }
            Err(error) => {
                for recording_branch in branches {
                    if let Err((branch, error)) = remove_recording_branch(recording_branch) {
                        log::error!("Could not remove preflight recording branch: {error}");
                        std::mem::forget(branch);
                    }
                }
                return Err(error);
            }
        }
        files.push(file);
    }
    Ok(Session {
        branches,
        native_recordings,
        files,
        source_keys: sources.iter().map(|source| source.key.clone()).collect(),
        started: std::time::Instant::now(),
        manifest_path: manifest_file,
        manifest,
        manifest_timecode_ranges,
    })
}

pub fn finish(session: &mut Session) -> Result<Vec<PathBuf>, String> {
    let branch_failures = finish_branches(&mut session.branches);
    let mut native_failures = Vec::new();
    let native_recordings = std::mem::take(&mut session.native_recordings);
    for mut native in native_recordings {
        native.session_end = std::time::Instant::now();
        let result = native.recording.finish();
        session.finalize_native_timecode(&mut native);
        if let Err(error) = result {
            session.set_file_status(
                &native.source_key,
                "finalization_failed",
                Some(error.clone()),
            )?;
            native_failures.push(format!("{}: {error}", native.source_key));
        }
    }
    for (source_key, error) in branch_failures {
        session.set_file_status(&source_key, "finalization_failed", Some(error.clone()))?;
        native_failures.push(format!("{source_key}: {error}"));
    }
    let timecode_keys = session
        .manifest_timecode_ranges
        .iter()
        .map(|(source_key, _, _)| source_key.clone())
        .collect::<Vec<_>>();
    for source_key in timecode_keys {
        session.capture_timecode_range(&source_key);
    }
    for (source_key, _fps, range) in &session.manifest_timecode_ranges {
        let Ok(range) = range.lock() else {
            continue;
        };
        let Some(start_frame) = range.start_frame else {
            continue;
        };
        let Some(end_frame_exclusive) = range.end_frame_exclusive else {
            continue;
        };
        if let Some(file) = session
            .manifest
            .files
            .iter_mut()
            .find(|file| file.source_key == *source_key)
        {
            if file.timecode_start.is_none() {
                file.timecode_start = Some(format_smpte(start_frame, gst::Fraction::new(30, 1)));
            }
            if file.timecode_end.is_none() {
                file.timecode_end = Some(format_smpte(
                    end_frame_exclusive.saturating_sub(1),
                    gst::Fraction::new(30, 1),
                ));
            }
            file.timecode_rate = Some("30/1".into());
            if file.timecode_basis.is_none() {
                file.timecode_basis = Some("shared_session_clock_mapped_source_pts".into());
            }
            file.drift_ppm = range.drift_ppm;
            file.max_sync_residual_ns = range.max_sync_residual_ns;
            file.drift_sample_count = range.drift_sample_count;
        }
    }
    for file in &session.files {
        let entry = session
            .manifest
            .files
            .iter()
            .find(|entry| entry.original == *file || entry.timecoded.as_ref() == Some(file))
            .expect("each output file has a manifest entry");
        let file_failed = matches!(
            entry.status.as_str(),
            "source_failed" | "finalization_failed"
        );
        if !file_failed
            && (!file.exists() || file.metadata().map(|metadata| metadata.len()).unwrap_or(0) == 0)
        {
            return Err(format!("Output did not finalize: {}", file.display()));
        }
    }
    let partial = !native_failures.is_empty()
        || session
            .manifest
            .files
            .iter()
            .any(|file| file.status != "recording" && file.status != "clean");
    session.manifest.status = if partial { "partial" } else { "clean" }.into();
    for file in &mut session.manifest.files {
        if file.status == "recording" {
            file.status = "clean".into();
        }
    }
    write_manifest(&session.manifest_path, &session.manifest)?;
    log::info!(
        "Recording session finalized in {:.2}s: {:?}",
        session.started.elapsed().as_secs_f64(),
        session.files
    );
    if partial {
        log::warn!(
            "Recording session finalized with per-source failures: {}",
            native_failures.join("; ")
        );
    }
    Ok(session
        .files
        .iter()
        .filter(|file| file.exists() && file.metadata().is_ok_and(|metadata| metadata.len() > 0))
        .cloned()
        .collect())
}

#[cfg(test)]
mod tests {
    use super::{
        attach_recording_branch, finish_branch, finish_branches, recording_branch_description,
    };
    use crate::sources::gstreamer::RecordingVideoFormat;
    use gstreamer as gst;
    use gstreamer::prelude::*;
    use std::time::Duration;

    #[test]
    fn compressed_video_selects_passthrough_mux_by_codec() {
        let h264 =
            recording_branch_description(false, Some(RecordingVideoFormat::H264), "/tmp/out.mkv")
                .unwrap();
        let jpeg =
            recording_branch_description(false, Some(RecordingVideoFormat::Jpeg), "/tmp/out.mov")
                .unwrap();
        assert!(h264.contains("h264parse"));
        assert!(h264.contains("config-interval=-1"));
        assert!(h264.contains("single-segment=true"));
        assert!(h264.contains("qtmux name=record_mux"));
        assert!(!h264.contains("matroskamux"));
        assert!(!h264.contains("x264enc"));
        assert!(jpeg.contains("qtmux name=record_mux"));
        assert!(!h264.contains("vp8enc"));
        assert!(!jpeg.contains("videoconvert"));
    }

    #[test]
    fn production_video_fallback_is_lossless_raw_not_vp8() {
        let description = recording_branch_description(false, None, "/tmp/out.mkv").unwrap();
        assert!(description.contains("format=I420"));
        assert!(description.contains("matroskamux"));
        assert!(!description.contains("vp8enc"));
    }

    #[test]
    fn audio_recording_is_24_bit_and_preserves_input_rate() {
        let description = recording_branch_description(true, None, "/tmp/audio.wav").unwrap();
        assert!(description.contains("format=S24LE"));
        assert!(description.contains("wavenc"));
        assert!(!description.contains("S16LE"));
        assert!(!description.contains("rate="));
        assert!(!description.contains("audioresample"));
    }

    #[test]
    fn source_filename_masks_expand_unique_source_and_take_values() {
        assert_eq!(
            super::expand_source_mask(
                "$source/$datetime_take$take",
                "Front webcam",
                7,
                "2026-12-26",
                "19_45_01",
            ),
            "Front_webcam/2026-12-26_19_45_01_take7"
        );
        assert_ne!(
            super::expand_source_mask("$source_$take", "Camera A", 1, "d", "t"),
            super::expand_source_mask("$source_$take", "Camera B", 1, "d", "t")
        );
        assert_eq!(
            super::safe_mask_path(&super::expand_source_mask(
                "$date/session_$take",
                "Camera",
                7,
                "2026-12-26",
                "19_45_01",
            )),
            std::path::PathBuf::from("2026-12-26/session_7")
        );
        assert_eq!(
            super::masked_output_path(
                std::path::Path::new("/tmp/out"),
                std::path::Path::new("Front/session.mov"),
                "mkv"
            ),
            std::path::PathBuf::from("/tmp/out/Front/session.mov.mkv")
        );
    }

    #[test]
    fn stopping_recording_branch_leaves_capture_pipeline_running() {
        gst::init().expect("GStreamer should initialize");
        let pipeline = gst::parse::launch(
            "videotestsrc is-live=true ! tee name=capture_tee capture_tee. ! queue ! fakesink name=preview_sink sync=false",
        )
        .expect("test capture pipeline should parse")
        .downcast::<gst::Pipeline>()
        .expect("test description should create a pipeline");
        let tee = pipeline
            .by_name("capture_tee")
            .expect("capture tee should exist");
        pipeline
            .set_state(gst::State::Playing)
            .expect("capture pipeline should start");

        let branch = attach_recording_branch(
            &pipeline,
            &tee,
            "queue ! fakesink name=record_sink sync=false",
            false,
            "test-source",
            None,
        )
        .expect("recording branch should attach");
        assert!(finish_branches(&mut vec![branch]).is_empty());

        let (state_result, state, _) = pipeline.state(gst::ClockTime::from_seconds(2));
        state_result.expect("capture pipeline state query should succeed");
        assert_eq!(
            state,
            gst::State::Playing,
            "recording stop must not stop the live capture pipeline"
        );
        pipeline
            .set_state(gst::State::Null)
            .expect("test capture pipeline should stop");
    }

    #[test]
    fn finalizing_one_source_branch_leaves_other_source_pipeline_running() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        gst::init().expect("GStreamer should initialize");
        let make_pipeline = || {
            gst::parse::launch(
                "videotestsrc is-live=true ! tee name=capture_tee capture_tee. ! queue ! fakesink sync=false",
            )
            .expect("test source pipeline should parse")
            .downcast::<gst::Pipeline>()
            .expect("test source should create a pipeline")
        };
        let first_pipeline = make_pipeline();
        let second_pipeline = make_pipeline();
        let first_tee = first_pipeline.by_name("capture_tee").unwrap();
        let second_tee = second_pipeline.by_name("capture_tee").unwrap();
        first_pipeline.set_state(gst::State::Playing).unwrap();
        second_pipeline.set_state(gst::State::Playing).unwrap();
        // Recording branches are attached to already-running capture pipelines in
        // production; attaching during the async PLAYING transition is racy.
        for pipeline in [&first_pipeline, &second_pipeline] {
            let (result, state, _) = pipeline.state(gst::ClockTime::from_seconds(5));
            result.expect("test source pipeline should reach its target state");
            assert_eq!(state, gst::State::Playing);
        }
        let first_branch = attach_recording_branch(
            &first_pipeline,
            &first_tee,
            "queue ! fakesink name=record_sink sync=false",
            false,
            "source-a",
            None,
        )
        .unwrap();
        let second_branch = attach_recording_branch(
            &second_pipeline,
            &second_tee,
            "queue ! fakesink name=record_sink sync=false",
            false,
            "source-b",
            None,
        )
        .unwrap();
        let observed = Arc::new(AtomicUsize::new(0));
        let counter = observed.clone();
        second_branch
            .tee_pad
            .add_probe(gst::PadProbeType::BUFFER, move |_, _| {
                counter.fetch_add(1, Ordering::Relaxed);
                gst::PadProbeReturn::Ok
            });
        std::thread::sleep(Duration::from_millis(100));
        finish_branch(first_branch, Duration::from_secs(2))
            .expect("first source file should finalize independently");
        let before = observed.load(Ordering::Relaxed);
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        let mut after = before;
        while after <= before && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
            after = observed.load(Ordering::Relaxed);
        }
        assert!(
            after > before,
            "the surviving source should keep producing buffers"
        );
        assert_eq!(
            second_pipeline.state(gst::ClockTime::ZERO).1,
            gst::State::Playing,
            "finishing one source must not stop another source pipeline"
        );
        finish_branch(second_branch, Duration::from_secs(2))
            .expect("remaining source file should finalize normally");
        first_pipeline.set_state(gst::State::Null).unwrap();
        second_pipeline.set_state(gst::State::Null).unwrap();
    }

    #[test]
    fn removing_compressed_recording_branch_keeps_decoded_preview_alive() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        gst::init().expect("GStreamer should initialize");
        if gst::ElementFactory::find("jpegenc").is_none()
            || gst::ElementFactory::find("jpegdec").is_none()
        {
            return;
        }
        let pipeline = gst::parse::launch(
            "videotestsrc is-live=true ! video/x-raw,width=64,height=64,framerate=15/1 ! jpegenc ! tee name=recording_tee recording_tee. ! queue ! decodebin ! videoconvert ! video/x-raw,format=RGBA ! tee name=capture_tee capture_tee. ! queue ! fakesink name=preview_sink sync=false",
        )
        .expect("compressed camera pipeline should parse")
        .downcast::<gst::Pipeline>()
        .expect("compressed camera source should create a pipeline");
        let recording_tee = pipeline.by_name("recording_tee").unwrap();
        let preview_sink = pipeline.by_name("preview_sink").unwrap();
        let preview_count = Arc::new(AtomicUsize::new(0));
        let counter = preview_count.clone();
        preview_sink.static_pad("sink").unwrap().add_probe(
            gst::PadProbeType::BUFFER,
            move |_, _| {
                counter.fetch_add(1, Ordering::Relaxed);
                gst::PadProbeReturn::Ok
            },
        );
        pipeline.set_state(gst::State::Playing).unwrap();
        let (result, state, _) = pipeline.state(gst::ClockTime::from_seconds(5));
        result.expect("compressed source should reach PLAYING");
        assert_eq!(state, gst::State::Playing);
        let branch = attach_recording_branch(
            &pipeline,
            &recording_tee,
            "queue ! fakesink name=record_sink sync=false",
            false,
            "mjpeg-camera",
            None,
        )
        .unwrap();
        std::thread::sleep(Duration::from_millis(300));
        finish_branch(branch, Duration::from_secs(2))
            .expect("compressed recording branch should finalize");
        let before = preview_count.load(Ordering::Relaxed);
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while preview_count.load(Ordering::Relaxed) <= before
            && std::time::Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            preview_count.load(Ordering::Relaxed) > before,
            "decoded preview must continue after compressed recording branch teardown"
        );
        let bus = pipeline.bus().unwrap();
        assert!(
            bus.pop_filtered(&[gst::MessageType::Error]).is_none(),
            "compressed source pipeline must not receive an error on recording stop"
        );
        assert_eq!(pipeline.state(gst::ClockTime::ZERO).1, gst::State::Playing);
        pipeline.set_state(gst::State::Null).unwrap();
    }

    #[test]
    fn robust_mjpeg_mov_branch_finalizes_without_recovery_sidecar() {
        gst::init().expect("GStreamer should initialize");
        if gst::ElementFactory::find("qtmux").is_none() {
            return;
        }
        let unique = format!(
            "{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let directory = std::env::temp_dir().join(format!("video-recorder-{unique}"));
        std::fs::create_dir_all(&directory).unwrap();
        let output = directory.join("test.mov");
        let pipeline = gst::parse::launch(
            "videotestsrc is-live=true ! video/x-raw,width=64,height=64,framerate=10/1 ! jpegenc ! tee name=capture_tee capture_tee. ! queue ! fakesink sync=false",
        )
        .expect("test MJPEG capture pipeline should parse")
        .downcast::<gst::Pipeline>()
        .expect("test description should create a pipeline");
        let tee = pipeline.by_name("capture_tee").expect("tee should exist");
        pipeline.set_state(gst::State::Playing).unwrap();
        let description = recording_branch_description(
            false,
            Some(RecordingVideoFormat::Jpeg),
            &output.to_string_lossy(),
        )
        .unwrap();
        let branch =
            attach_recording_branch(&pipeline, &tee, &description, true, "test-source", None)
                .unwrap_or_else(|error| {
                    panic!("robust qtmux branch should attach ({description}): {error}")
                });
        std::thread::sleep(std::time::Duration::from_millis(300));
        assert!(finish_branches(&mut vec![branch]).is_empty());
        pipeline.set_state(gst::State::Null).unwrap();
        assert!(output.metadata().unwrap().len() > 0);
        assert!(!directory.join("test.mov.recovery").exists());
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn removing_recording_branch_does_not_fail_source_pipeline() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        gst::init().expect("GStreamer should initialize");
        let pipeline = gst::parse::launch(
            "videotestsrc is-live=true ! tee name=recording_tee recording_tee. ! queue ! fakesink name=preview_sink sync=false",
        )
        .expect("test source pipeline should parse")
        .downcast::<gst::Pipeline>()
        .expect("test description should create a pipeline");
        let tee = pipeline
            .by_name("recording_tee")
            .expect("recording tee should exist");
        let preview_sink = pipeline
            .by_name("preview_sink")
            .expect("preview sink should exist");
        let preview_pad = preview_sink
            .static_pad("sink")
            .expect("preview sink should have a sink pad");
        let preview_buffers = Arc::new(AtomicUsize::new(0));
        let counter = preview_buffers.clone();
        preview_pad.add_probe(gst::PadProbeType::BUFFER, move |_, _| {
            counter.fetch_add(1, Ordering::Relaxed);
            gst::PadProbeReturn::Ok
        });
        pipeline
            .set_state(gst::State::Playing)
            .expect("source pipeline should start");
        let (result, state, _) = pipeline.state(gst::ClockTime::from_seconds(5));
        result.expect("source pipeline should reach PLAYING");
        assert_eq!(state, gst::State::Playing);

        let branch = attach_recording_branch(
            &pipeline,
            &tee,
            "queue ! fakesink name=record_sink sync=false",
            false,
            "test-source",
            None,
        )
        .expect("recording branch should attach");
        std::thread::sleep(Duration::from_millis(200));
        assert!(finish_branches(&mut vec![branch]).is_empty());
        std::thread::sleep(Duration::from_millis(200));

        let bus = pipeline.bus().expect("pipeline should have a bus");
        let error = bus.pop_filtered(&[gst::MessageType::Error]);
        assert!(
            error.is_none(),
            "removing a recording branch must not post a pipeline error: {:?}",
            error.map(|message| format!("{:?}", message.view()))
        );
        let before = preview_buffers.load(Ordering::Relaxed);
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        let mut after = before;
        while after <= before && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
            after = preview_buffers.load(Ordering::Relaxed);
        }
        assert!(
            after > before,
            "preview branch must keep receiving buffers after recording branch removal"
        );
        let (result, state, _) = pipeline.state(gst::ClockTime::from_seconds(2));
        result.expect("source pipeline state query should succeed");
        assert_eq!(state, gst::State::Playing);
        pipeline
            .set_state(gst::State::Null)
            .expect("test source pipeline should stop");
    }

    #[test]
    fn source_pipeline_survives_repeated_recording_cycles() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        gst::init().expect("GStreamer should initialize");
        let pipeline = gst::parse::launch(
            "videotestsrc is-live=true ! tee name=capture_tee capture_tee. ! queue ! fakesink name=preview_sink sync=false",
        )
        .unwrap()
        .downcast::<gst::Pipeline>()
        .unwrap();
        let tee = pipeline.by_name("capture_tee").unwrap();
        let sink = pipeline.by_name("preview_sink").unwrap();
        let count = Arc::new(AtomicUsize::new(0));
        let observed = count.clone();
        sink.static_pad("sink")
            .unwrap()
            .add_probe(gst::PadProbeType::BUFFER, move |_, _| {
                observed.fetch_add(1, Ordering::Relaxed);
                gst::PadProbeReturn::Ok
            });
        pipeline.set_state(gst::State::Playing).unwrap();
        let (result, state, _) = pipeline.state(gst::ClockTime::from_seconds(5));
        result.unwrap();
        assert_eq!(state, gst::State::Playing);
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while count.load(Ordering::Relaxed) == 0 && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            count.load(Ordering::Relaxed) > 0,
            "preview should start before attaching recorder branches"
        );

        for cycle in 0..3 {
            let branch = attach_recording_branch(
                &pipeline,
                &tee,
                "queue ! fakesink name=record_sink sync=false",
                false,
                &format!("source-{cycle}"),
                None,
            )
            .unwrap();
            finish_branch(branch, Duration::from_secs(2)).unwrap();
            let before = count.load(Ordering::Relaxed);
            let deadline = std::time::Instant::now() + Duration::from_secs(2);
            while count.load(Ordering::Relaxed) == before && std::time::Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
            assert!(
                count.load(Ordering::Relaxed) > before,
                "preview flow stopped after cycle {cycle}"
            );
            assert_eq!(pipeline.state(gst::ClockTime::ZERO).1, gst::State::Playing);
        }
        pipeline.set_state(gst::State::Null).unwrap();
    }
}
