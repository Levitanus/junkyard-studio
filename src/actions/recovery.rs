use std::{
    fs,
    path::{Path, PathBuf},
};

use gstreamer as gst;
use gstreamer::prelude::*;
use serde::{Deserialize, Serialize};

const MANIFEST_PREFIX: &str = ".video-recorder-";
const MANIFEST_SUFFIX: &str = ".manifest.json";

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RecordingManifest {
    pub version: u32,
    pub session_id: String,
    pub status: String,
    #[serde(default)]
    pub timeline_origin_offset_ms: i64,
    pub files: Vec<RecordingFile>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RecordingFile {
    #[serde(default)]
    pub source_key: String,
    pub original: PathBuf,
    pub recovery: Option<PathBuf>,
    pub recovered: Option<PathBuf>,
    pub status: String,
    pub error: Option<String>,
    #[serde(default)]
    pub source_offset_ms: i64,
    #[serde(default)]
    pub timeline_offset_ms: i64,
    #[serde(default)]
    pub timecode_start: Option<String>,
    #[serde(default)]
    pub timecode_end: Option<String>,
    #[serde(default)]
    pub timecode_rate: Option<String>,
    #[serde(default)]
    pub timecode_basis: Option<String>,
    #[serde(default)]
    pub drift_ppm: Option<f64>,
    #[serde(default)]
    pub max_sync_residual_ns: Option<u64>,
    #[serde(default)]
    pub drift_sample_count: u64,
    #[serde(default)]
    pub timecode_error: Option<String>,
    /// Stream-copied MOV with a session `tmcd` track (native scrcpy captures).
    #[serde(default)]
    pub timecoded: Option<PathBuf>,
}

pub fn manifest_path(directory: &Path, session_id: &str) -> PathBuf {
    directory.join(format!("{MANIFEST_PREFIX}{session_id}{MANIFEST_SUFFIX}"))
}

pub fn recovered_path(original: &Path) -> PathBuf {
    let parent = original.parent().unwrap_or_else(|| Path::new("."));
    let stem = original
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or("recording");
    parent.join(format!("{stem}.recovered.mov"))
}

pub fn write_manifest(path: &Path, manifest: &RecordingManifest) -> Result<(), String> {
    let bytes = serde_json::to_vec_pretty(manifest).map_err(|error| error.to_string())?;
    let mut temp_name = path.as_os_str().to_os_string();
    temp_name.push(".tmp");
    let temp_path = PathBuf::from(temp_name);
    let mut temp_file = fs::File::create(&temp_path).map_err(|error| {
        format!(
            "Could not create temporary recording manifest '{}': {error}",
            temp_path.display()
        )
    })?;
    use std::io::Write;
    temp_file.write_all(&bytes).map_err(|error| {
        format!(
            "Could not write recording manifest '{}': {error}",
            temp_path.display()
        )
    })?;
    temp_file.sync_all().map_err(|error| {
        format!(
            "Could not flush recording manifest '{}': {error}",
            temp_path.display()
        )
    })?;
    fs::rename(&temp_path, path).map_err(|error| {
        let _ = fs::remove_file(&temp_path);
        format!(
            "Could not atomically update recording manifest '{}': {error}",
            path.display()
        )
    })
}

fn recover_one(original: &Path, recovery: &Path, output: &Path) -> Result<(), String> {
    if !gst::ElementFactory::find("qtmoovrecover").is_some() {
        return Err("GStreamer qtmoovrecover plugin is unavailable".into());
    }
    if !original.is_file() || !recovery.is_file() {
        return Err("The incomplete MOV or its recovery sidecar is missing".into());
    }
    if output.exists() {
        return Err(format!(
            "Recovery output already exists; refusing to overwrite '{}'",
            output.display()
        ));
    }

    let recover = gst::ElementFactory::make("qtmoovrecover")
        .build()
        .map_err(|error| format!("Could not create qtmoovrecover: {error}"))?;
    for property in ["broken-input", "recovery-input", "fixed-output"] {
        if recover.find_property(property).is_none() {
            return Err(format!(
                "Installed qtmoovrecover lacks required '{property}' property"
            ));
        }
    }
    recover.set_property("broken-input", original.to_string_lossy().as_ref());
    recover.set_property("recovery-input", recovery.to_string_lossy().as_ref());
    recover.set_property("fixed-output", output.to_string_lossy().as_ref());

    let pipeline = recover
        .downcast::<gst::Pipeline>()
        .map_err(|_| "qtmoovrecover did not create a pipeline".to_string())?;
    pipeline
        .set_state(gst::State::Playing)
        .map_err(|error| format!("Could not start MOV recovery: {error}"))?;
    let result = match pipeline.bus() {
        Some(bus) => match bus.timed_pop_filtered(
            gst::ClockTime::from_seconds(300),
            &[gst::MessageType::Eos, gst::MessageType::Error],
        ) {
            Some(message) if message.type_() == gst::MessageType::Eos => Ok(()),
            Some(message) => {
                let error = match message.view() {
                    gst::MessageView::Error(error) => match error.debug() {
                        Some(debug) => format!("{}: {debug}", error.error()),
                        None => error.error().to_string(),
                    },
                    _ => "qtmoovrecover failed".into(),
                };
                Err(error)
            }
            None => Err("Timed out waiting for qtmoovrecover to finish".into()),
        },
        None => Err("qtmoovrecover pipeline has no message bus".into()),
    };
    let _ = pipeline.set_state(gst::State::Null);
    result?;

    if !output.is_file()
        || fs::metadata(output)
            .map(|metadata| metadata.len() == 0)
            .unwrap_or(true)
    {
        return Err("Recovery reported completion but produced no non-empty output".into());
    }
    Ok(())
}

fn validate_mov(path: &Path) -> Result<(), String> {
    if !path.is_file() {
        return Err("The MOV file is missing".into());
    }
    let pipeline = gst::parse::launch(&format!(
        "filesrc location=\"{}\" ! qtdemux name=demux demux.video_0 ! fakesink sync=false",
        path.to_string_lossy().replace('"', "\\\"")
    ))
    .map_err(|error| format!("Could not create MOV validation pipeline: {error}"))?
    .downcast::<gst::Pipeline>()
    .map_err(|_| "MOV validation did not create a pipeline".to_string())?;
    pipeline
        .set_state(gst::State::Playing)
        .map_err(|error| format!("Could not start MOV validation: {error}"))?;
    let result = match pipeline.bus() {
        Some(bus) => match bus.timed_pop_filtered(
            gst::ClockTime::from_seconds(30),
            &[gst::MessageType::Eos, gst::MessageType::Error],
        ) {
            Some(message) if message.type_() == gst::MessageType::Eos => Ok(()),
            Some(message) => {
                let detail = match message.view() {
                    gst::MessageView::Error(error) => error.error().to_string(),
                    _ => "MOV demux validation failed".into(),
                };
                Err(detail)
            }
            None => Err("Timed out while validating interrupted MOV".into()),
        },
        None => Err("MOV validation pipeline has no message bus".into()),
    };
    let _ = pipeline.set_state(gst::State::Null);
    result
}

/// Examines only app-owned manifest entries still marked as recording.
/// Robust MOVs are validated in-place; legacy sidecar recovery, if requested by
/// a manifest, writes a distinct output. Inputs are never modified or removed.
pub fn recover_pending(directory: &Path) -> Vec<String> {
    let mut reports = Vec::new();
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return reports,
        Err(error) => {
            reports.push(format!(
                "Could not scan recording manifests in '{}': {error}",
                directory.display()
            ));
            return reports;
        }
    };

    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if !name.starts_with(MANIFEST_PREFIX) || !name.ends_with(MANIFEST_SUFFIX) {
            continue;
        }
        let mut manifest: RecordingManifest = match fs::read(&path)
            .map_err(|error| error.to_string())
            .and_then(|bytes| {
                serde_json::from_slice::<RecordingManifest>(&bytes)
                    .map_err(|error| error.to_string())
            }) {
            Ok(manifest)
                if matches!(manifest.version, 1 | 2 | 3) && manifest.status == "recording" =>
            {
                manifest
            }
            Ok(_) => continue,
            Err(error) => {
                reports.push(format!(
                    "Could not read app recording manifest '{}': {error}",
                    path.display()
                ));
                continue;
            }
        };

        let mut attempted = false;
        for file in &mut manifest.files {
            if file.status != "recording"
                || file
                    .original
                    .extension()
                    .is_none_or(|extension| extension != "mov")
            {
                continue;
            }
            attempted = true;
            let result = if let Some(recovery) = file.recovery.as_deref() {
                let output = file
                    .recovered
                    .clone()
                    .unwrap_or_else(|| recovered_path(&file.original));
                file.recovered = Some(output.clone());
                recover_one(&file.original, recovery, &output)
            } else {
                validate_mov(&file.original)
            };
            match result {
                Ok(()) => {
                    file.status = if file.recovered.is_some() {
                        "recovered".into()
                    } else {
                        "playable".into()
                    };
                    file.error = None;
                    reports.push(if let Some(output) = &file.recovered {
                        format!(
                            "Recovered '{}' to '{}'",
                            file.original.display(),
                            output.display()
                        )
                    } else {
                        format!("Interrupted MOV is playable: '{}'", file.original.display())
                    });
                }
                Err(error) => {
                    file.status = "recovery_failed".into();
                    file.error = Some(error.clone());
                    reports.push(format!(
                        "Could not recover '{}': {error}",
                        file.original.display()
                    ));
                }
            }
        }
        if attempted {
            manifest.status = if manifest
                .files
                .iter()
                .any(|file| matches!(file.status.as_str(), "recovered" | "playable"))
            {
                "playable".into()
            } else {
                "recovery_failed".into()
            };
            if let Err(error) = write_manifest(&path, &manifest) {
                reports.push(error);
            }
        }
    }
    reports
}

#[cfg(test)]
mod tests {
    use super::{
        RecordingFile, RecordingManifest, manifest_path, recover_pending, recovered_path,
        validate_mov, write_manifest,
    };
    use gst::prelude::*;
    use gstreamer as gst;
    use std::fs;
    use std::path::Path;

    #[test]
    fn recovery_paths_are_distinct_from_original() {
        let original = Path::new("/tmp/take_cam.mov");
        assert_eq!(
            recovered_path(original),
            Path::new("/tmp/take_cam.recovered.mov")
        );
        assert_ne!(recovered_path(original), original);
    }

    #[test]
    fn manifest_filename_is_app_scoped() {
        assert_eq!(
            manifest_path(Path::new("/tmp"), "take-1"),
            Path::new("/tmp/.video-recorder-take-1.manifest.json")
        );
    }

    #[test]
    fn manifest_round_trips() {
        let manifest = RecordingManifest {
            version: 1,
            session_id: "take-1".into(),
            status: "recording".into(),
            timeline_origin_offset_ms: 0,
            files: vec![RecordingFile {
                source_key: "v4l2:cam".into(),
                original: Path::new("cam.mov").into(),
                recovery: Some(Path::new("cam.mov.recovery").into()),
                recovered: None,
                status: "recording".into(),
                error: None,
                source_offset_ms: 0,
                timeline_offset_ms: 0,
                timecode_start: Some("00:00:00:00".into()),
                timecode_end: None,
                timecode_rate: Some("30/1".into()),
                timecode_basis: Some("shared_session".into()),
                drift_ppm: None,
                max_sync_residual_ns: None,
                drift_sample_count: 0,
                timecode_error: None,
                timecoded: None,
            }],
        };
        let encoded = serde_json::to_vec(&manifest).unwrap();
        let decoded: RecordingManifest = serde_json::from_slice(&encoded).unwrap();
        assert_eq!(decoded.session_id, "take-1");
        assert_eq!(decoded.files.len(), 1);
        assert_eq!(decoded.files[0].source_key, "v4l2:cam");
    }

    #[test]
    fn legacy_manifest_defaults_timeline_offsets_to_zero() {
        let decoded: RecordingManifest = serde_json::from_str(
            r#"{"version":1,"session_id":"legacy","status":"recording","files":[{"original":"cam.mov","recovery":null,"recovered":null,"status":"recording","error":null}]}"#,
        )
        .expect("version-1 manifest should remain readable");
        assert_eq!(decoded.timeline_origin_offset_ms, 0);
        assert_eq!(decoded.files[0].source_key, "");
        assert_eq!(decoded.files[0].source_offset_ms, 0);
        assert_eq!(decoded.files[0].timeline_offset_ms, 0);
    }

    #[test]
    fn pending_recovery_failure_preserves_inputs_and_records_status() {
        gst::init().expect("GStreamer should initialize");
        let unique = format!(
            "{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let directory = std::env::temp_dir().join(format!("video-recorder-recovery-{unique}"));
        fs::create_dir_all(&directory).unwrap();
        let original = directory.join("unfinished.mov");
        fs::write(&original, b"incomplete original bytes").unwrap();
        let output = recovered_path(&original);
        let manifest_file = manifest_path(&directory, "take-1");
        let manifest = RecordingManifest {
            version: 1,
            session_id: "take-1".into(),
            status: "recording".into(),
            timeline_origin_offset_ms: 0,
            files: vec![RecordingFile {
                source_key: "v4l2:cam".into(),
                original: original.clone(),
                recovery: None,
                recovered: None,
                status: "recording".into(),
                error: None,
                source_offset_ms: 0,
                timeline_offset_ms: 0,
                timecode_start: None,
                timecode_end: None,
                timecode_rate: None,
                timecode_basis: None,
                drift_ppm: None,
                max_sync_residual_ns: None,
                drift_sample_count: 0,
                timecode_error: None,
                timecoded: None,
            }],
        };
        write_manifest(&manifest_file, &manifest).unwrap();
        let reports = recover_pending(&directory);
        assert!(!reports.is_empty());
        assert_eq!(fs::read(&original).unwrap(), b"incomplete original bytes");
        assert!(!output.exists());
        let manifest: RecordingManifest =
            serde_json::from_slice(&fs::read(&manifest_file).unwrap()).unwrap();
        assert_eq!(manifest.status, "recovery_failed");
        assert_eq!(manifest.files[0].status, "recovery_failed");
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn robust_mux_interrupted_mov_remains_demuxable() {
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
        let directory = std::env::temp_dir().join(format!("video-recorder-crash-{unique}"));
        fs::create_dir_all(&directory).unwrap();
        let original = directory.join("interrupted.mov");
        let pipeline = gst::parse::launch(&format!(
            "videotestsrc is-live=true ! video/x-raw,width=64,height=64,framerate=30/1 ! jpegenc ! qtmux reserved-max-duration=3600000000000 reserved-moov-update-period=100000000 ! filesink location=\"{}\"",
            original.display()
        ))
        .expect("disposable crash-test pipeline should parse")
        .downcast::<gst::Pipeline>()
        .expect("test pipeline should be a GStreamer pipeline");
        pipeline.set_state(gst::State::Playing).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(350));
        pipeline.set_state(gst::State::Null).unwrap();
        assert!(original.is_file());
        let original_bytes = fs::read(&original).unwrap();
        validate_mov(&original).expect("robust MOV checkpoint should remain demuxable");
        assert_eq!(fs::read(&original).unwrap(), original_bytes);
        fs::remove_dir_all(directory).unwrap();
    }
}
