use std::{
    fs::{self, File},
    io,
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
    thread,
    time::Duration,
};

use gstreamer as gst;
use gstreamer::prelude::*;

pub struct Source {
    pub key: String,
    pub pipeline: gst::Pipeline,
    pub tee: gst::Element,
    pub is_audio: bool,
}

pub struct Session {
    pipelines: Vec<gst::Pipeline>,
    files: Vec<PathBuf>,
    started: std::time::Instant,
}

impl Session {
    pub fn files(&self) -> &[PathBuf] {
        &self.files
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
) -> Result<(), String> {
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
    let sink = branch
        .static_pad("sink")
        .ok_or_else(|| "Recording branch has no sink pad".to_string())?;
    src.link(&sink).map_err(|error| {
        log::error!("Could not link tee pad to recording branch: {error:?}");
        format!("Could not link recording branch: {error:?}")
    })?;
    branch.sync_state_with_parent().map_err(|error| {
        log::error!("Could not synchronize recording branch state: {error}");
        error.to_string()
    })?;
    Ok(())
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
    let mut pipelines = Vec::new();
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
        let branch = if source.is_audio {
            format!(
                "queue ! audioconvert ! audioresample ! audio/x-raw,format=S16LE,rate=48000,channels=2 ! wavenc ! filesink location=\"{escaped}\""
            )
        } else {
            format!(
                "queue ! videoconvert ! video/x-raw,format=I420 ! vp8enc deadline=1 cpu-used=8 target-bitrate=5000000 ! matroskamux ! filesink location=\"{escaped}\""
            )
        };
        attach_recording_branch(&source.pipeline, &source.tee, &branch)?;
        pipelines.push(source.pipeline.clone());
        files.push(file);
    }
    Ok(Session {
        pipelines,
        files,
        started: std::time::Instant::now(),
    })
}

pub fn finish(session: Session) -> Result<Vec<PathBuf>, String> {
    log::info!(
        "Stopping recording and sending EOS to {} pipeline(s)",
        session.pipelines.len()
    );
    for pipeline in &session.pipelines {
        if !pipeline.send_event(gst::event::Eos::new()) {
            log::warn!("Could not send EOS to a recording pipeline");
        }
    }
    let deadline = std::time::Instant::now() + Duration::from_secs(8);
    let eos_received = loop {
        if std::time::Instant::now() >= deadline {
            break false;
        }
        let all_done = session.pipelines.iter().all(|pipeline| {
            pipeline
                .bus()
                .and_then(|bus| bus.pop_filtered(&[gst::MessageType::Eos]))
                .is_some()
        });
        if all_done {
            log::debug!("All recording pipelines reached EOS");
            break true;
        }
        thread::sleep(Duration::from_millis(50));
    };
    if !eos_received {
        log::error!("Timed out waiting for recording pipelines to finalize (8s)");
    }
    for pipeline in &session.pipelines {
        if let Err(error) = pipeline.set_state(gst::State::Null) {
            log::warn!("Could not stop recording pipeline: {error}");
        }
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
    Ok(session.files)
}
