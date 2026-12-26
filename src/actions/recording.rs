use std::{
    fs::{self, File},
    io,
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
    sync::mpsc::{self, Receiver},
    time::Duration,
};

use gstreamer as gst;
use gstreamer::prelude::*;

pub struct Source {
    pub key: String,
    pub pipeline: gst::Pipeline,
    pub tee: gst::Element,
    pub is_audio: bool,
    pub video_format: Option<crate::sources::gstreamer::RecordingVideoFormat>,
    pub native_scrcpy: Option<crate::sources::scrcpy::Config>,
}

pub struct Session {
    branches: Vec<RecordingBranch>,
    native_recordings: Vec<NativeRecordingFile>,
    files: Vec<PathBuf>,
    started: std::time::Instant,
}

struct NativeRecordingFile {
    recording: crate::sources::scrcpy::NativeRecording,
}

struct RecordingBranch {
    pipeline: gst::Pipeline,
    bin: gst::Bin,
    tee: gst::Element,
    tee_pad: gst::Pad,
    bin_sink: gst::Pad,
    eos: Receiver<()>,
    eos_sent: bool,
    eos_received: bool,
}

impl Session {
    pub fn files(&self) -> &[PathBuf] {
        &self.files
    }

    pub fn check_health(&mut self) -> Result<(), String> {
        for native in &mut self.native_recordings {
            native.recording.check()?;
        }
        Ok(())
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
            .as_secs()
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
) -> Result<RecordingBranch, String> {
    log::debug!("Adding recording branch: {description}");
    let branch = gst::parse::bin_from_description(description, true).map_err(|error| {
        log::error!("Could not parse recording branch: {error}");
        error.to_string()
    })?;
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
        pipeline: pipeline.clone(),
        bin: branch,
        tee: tee.clone(),
        tee_pad: src,
        bin_sink,
        eos: eos_rx,
        eos_sent: false,
        eos_received: false,
    })
}

fn remove_recording_branch(branch: RecordingBranch) {
    if let Err(error) = branch.bin.set_state(gst::State::Null) {
        log::warn!("Could not stop recording branch: {error}");
    }
    if branch.tee_pad.is_linked()
        && let Some(sink_pad) = branch.bin.static_pad("sink")
        && let Err(error) = branch.tee_pad.unlink(&sink_pad)
    {
        log::warn!("Could not unlink recording branch from tee: {error:?}");
    }
    branch.tee.release_request_pad(&branch.tee_pad);
    if let Err(error) = branch.pipeline.remove(&branch.bin) {
        log::warn!("Could not remove recording branch from pipeline: {error}");
    }
}

fn finish_branches(branches: &mut Vec<RecordingBranch>) -> Result<(), String> {
    log::info!(
        "Sending downstream EOS to {} recording branch(es)",
        branches.len()
    );
    for branch in branches.iter_mut() {
        if !branch.eos_sent && !branch.bin_sink.send_event(gst::event::Eos::new()) {
            log::warn!(
                "Could not send EOS to recording branch on {}",
                branch.tee_pad.name()
            );
        } else {
            log::debug!("EOS queued for recording branch {}", branch.tee_pad.name());
            branch.eos_sent = true;
        }
    }
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    let mut failed = Vec::new();
    for branch in branches.iter_mut().filter(|branch| !branch.eos_received) {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if branch.eos.recv_timeout(remaining).is_ok() {
            log::debug!(
                "EOS reached recording filesink on {}",
                branch.tee_pad.name()
            );
            branch.eos_received = true;
        } else {
            failed.push(branch.tee_pad.name().to_string());
        }
    }
    if !failed.is_empty() {
        // Keep the muxers and the session handles alive so the user can retry finalization.
        return Err(format!(
            "Timed out waiting for recording branches to finalize: {}",
            failed.join(", ")
        ));
    }
    for branch in branches.drain(..) {
        remove_recording_branch(branch);
    }
    Ok(())
}

fn recording_branch_description(
    is_audio: bool,
    video_format: Option<crate::sources::gstreamer::RecordingVideoFormat>,
    escaped_path: &str,
) -> Result<String, String> {
    if is_audio {
        Ok(format!(
            "queue ! audioconvert ! audioresample ! audio/x-raw,format=S16LE,rate=48000,channels=2 ! wavenc ! filesink name=record_sink location=\"{escaped_path}\""
        ))
    } else {
        let encoded: String = match video_format {
            Some(crate::sources::gstreamer::RecordingVideoFormat::H264)
            | Some(crate::sources::gstreamer::RecordingVideoFormat::Jpeg) => {
                "queue ! matroskamux".into()
            }
            None => "queue ! videoconvert ! video/x-raw,format=I420 ! matroskamux".into(),
        };
        Ok(format!(
            "{encoded} ! filesink name=record_sink location=\"{escaped_path}\""
        ))
    }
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
    let mut branches: Vec<RecordingBranch> = Vec::new();
    let mut native_recordings: Vec<NativeRecordingFile> = Vec::new();
    let mut files = Vec::new();
    for (index, source) in sources.iter().enumerate() {
        let suffix = if source.is_audio { "wav" } else { "mkv" };
        let file = directory.join(format!(
            "{stamp}_{:02}_{}.{}",
            index + 1,
            safe_name(&source.key),
            suffix
        ));
        let escaped = file
            .to_string_lossy()
            .replace('\\', "\\\\")
            .replace('"', "\\\"");
        if let Some(config) = &source.native_scrcpy {
            if file.exists() {
                if let Err(error) = fs::remove_file(&file) {
                    for recording in &mut native_recordings {
                        let _ = recording.recording.finish();
                    }
                    for branch in branches {
                        remove_recording_branch(branch);
                    }
                    return Err(format!(
                        "Could not remove previous native scrcpy output '{}': {error}",
                        file.display()
                    ));
                }
            }
            match crate::sources::scrcpy::start_native_recording(config, file.clone()) {
                Ok(recording) => {
                    native_recordings.push(NativeRecordingFile { recording });
                    files.push(file);
                    continue;
                }
                Err(error) => {
                    for recording in &mut native_recordings {
                        let _ = recording.recording.finish();
                    }
                    for branch in branches {
                        remove_recording_branch(branch);
                    }
                    return Err(error);
                }
            }
        }
        let branch =
            match recording_branch_description(source.is_audio, source.video_format, &escaped) {
                Ok(branch) => branch,
                Err(error) => {
                    for recording in &mut native_recordings {
                        let _ = recording.recording.finish();
                    }
                    for recording_branch in branches {
                        remove_recording_branch(recording_branch);
                    }
                    return Err(error);
                }
            };
        let record_tee = match source.video_format {
            Some(_) => source
                .pipeline
                .by_name("recording_tee")
                .ok_or_else(|| "Compressed recording tee is missing".to_string())?,
            None => source.tee.clone(),
        };
        match attach_recording_branch(&source.pipeline, &record_tee, &branch) {
            Ok(recording_branch) => branches.push(recording_branch),
            Err(error) => {
                for recording in &mut native_recordings {
                    let _ = recording.recording.finish();
                }
                for recording_branch in branches {
                    remove_recording_branch(recording_branch);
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
        started: std::time::Instant::now(),
    })
}

pub fn finish(session: &mut Session) -> Result<Vec<PathBuf>, String> {
    finish_branches(&mut session.branches)?;
    let mut native_failures = Vec::new();
    for native in &mut session.native_recordings {
        if let Err(error) = native.recording.finish() {
            native_failures.push(error);
        }
    }
    if !native_failures.is_empty() {
        return Err(native_failures.join("; "));
    }
    for file in &session.files {
        if !file.exists() || file.metadata().map(|metadata| metadata.len()).unwrap_or(0) == 0 {
            return Err(format!("Output did not finalize: {}", file.display()));
        }
    }
    log::info!(
        "Recording session finalized in {:.2}s: {:?}",
        session.started.elapsed().as_secs_f64(),
        session.files
    );
    Ok(session.files.clone())
}

#[cfg(test)]
mod tests {
    use super::{attach_recording_branch, finish_branches, recording_branch_description};
    use crate::sources::gstreamer::RecordingVideoFormat;
    use gstreamer as gst;
    use gstreamer::prelude::*;

    #[test]
    fn production_video_branches_copy_compressed_codecs() {
        for codec in [RecordingVideoFormat::H264, RecordingVideoFormat::Jpeg] {
            let description =
                recording_branch_description(false, Some(codec), "/tmp/out.mkv").unwrap();
            assert!(description.contains("matroskamux"));
            assert!(!description.contains("vp8enc"));
            assert!(!description.contains("videoconvert"));
        }
    }

    #[test]
    fn production_video_fallback_is_lossless_raw_not_vp8() {
        let description = recording_branch_description(false, None, "/tmp/out.mkv").unwrap();
        assert!(description.contains("format=I420"));
        assert!(description.contains("matroskamux"));
        assert!(!description.contains("vp8enc"));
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
        )
        .expect("recording branch should attach");
        finish_branches(&mut vec![branch]).expect("recording branch should finalize");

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
}
