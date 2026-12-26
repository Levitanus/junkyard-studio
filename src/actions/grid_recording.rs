use std::{
    fs,
    io::{BufRead, BufReader, Read},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::Instant,
};

use crate::{
    actions::{recording, recovery::RecordingManifest},
    sources::{gstreamer::RecordingVideoFormat, scrcpy},
};
use gstreamer as gst;

pub struct Source {
    pub key: String,
    pub pipeline: gst::Pipeline,
    pub tee: gst::Element,
    pub recording_tee: Option<gst::Element>,
    pub video_format: Option<RecordingVideoFormat>,
    pub native_scrcpy: Option<scrcpy::Config>,
    pub is_audio: bool,
    pub timeline_offset_ms: i64,
    pub timecode_fps: Option<gst::Fraction>,
}

pub struct Session {
    recording: Option<recording::Session>,
    manifest: Option<RecordingManifest>,
    recording_directory: PathBuf,
    output: PathBuf,
    started: Instant,
}

pub struct Encoding {
    manifest: RecordingManifest,
    recording_directory: PathBuf,
    output: PathBuf,
    started: Instant,
    duration_ms: Option<u64>,
}

impl Encoding {
    pub fn output(&self) -> &Path {
        &self.output
    }

    pub fn duration_ms(&self) -> Option<u64> {
        self.duration_ms
    }
}

impl Session {
    pub fn file(&self) -> &Path {
        &self.output
    }
}

fn run_ffmpeg(
    manifest: &RecordingManifest,
    output: &Path,
    mut report_progress: impl FnMut(u64),
) -> Result<(), String> {
    let videos = manifest
        .files
        .iter()
        .enumerate()
        .filter(|(_, file)| {
            file.original
                .extension()
                .is_some_and(|ext| ext != "wav" && !file.source_key.starts_with("jack_audio:"))
        })
        .collect::<Vec<_>>();
    let audios = manifest
        .files
        .iter()
        .enumerate()
        .filter(|(_, file)| {
            file.source_key.starts_with("jack_audio:")
                || file.original.extension().is_some_and(|ext| ext == "wav")
        })
        .collect::<Vec<_>>();
    if videos.is_empty() {
        return Err("Grid composition needs at least one video recording".into());
    }

    let columns = (videos.len() as f64).sqrt().ceil() as usize;
    // Start the rendered grid at the first instant for which every selected
    // source has media. Video MOVs have a tmcd start position; WAV has no
    // embedded timing and its file-local sample zero remains take time zero.
    // Seek each file from its actual media origin to the common overlap point.
    let timeline_start_ms = file_timeline_start_ms;
    let sync_origin_ms = videos
        .iter()
        .map(|(_, file)| timeline_start_ms(file))
        .chain(audios.iter().map(|(_, file)| timeline_start_ms(file)))
        .max()
        .unwrap_or(0);
    let mut args = vec!["-hide_banner".to_string(), "-y".to_string()];
    for file in manifest.files.iter() {
        let input = file.timecoded.as_ref().unwrap_or(&file.original);
        let input_origin_ms = file_media_origin_on_timeline_ms(file);
        let seek_ms = input_seek_ms(file, sync_origin_ms);
        if seek_ms > 0 {
            let seek = format!("{:.3}", seek_ms as f64 / 1000.0);
            log::info!(
                "Grid input '{}' timeline placement starts at {} ms (media origin {} ms); seeking {} ms to common timeline origin {} ms",
                file.source_key,
                timeline_start_ms(file),
                input_origin_ms,
                seek_ms,
                sync_origin_ms
            );
            args.extend(["-ss".into(), seek]);
        } else {
            log::info!(
                "Grid input '{}' media origin {} ms is at/after common origin {} ms; no input seek",
                file.source_key,
                input_origin_ms,
                sync_origin_ms
            );
        }
        args.extend(["-i".into(), input.to_string_lossy().into_owned()]);
    }

    let mut filters = Vec::new();
    let mut video_labels = Vec::new();
    for (index, (input_index, _file)) in videos.iter().enumerate() {
        let label = format!("v{index}");
        filters.push(format!(
            "[{input_index}:v:0]setpts=PTS-STARTPTS,scale=640:360:force_original_aspect_ratio=decrease,pad=640:360:(ow-iw)/2:(oh-ih)/2:black[{label}]"
        ));
        video_labels.push(format!("[{label}]"));
    }
    let layout = (0..videos.len())
        .map(|index| format!("{}_{}", (index % columns) * 640, (index / columns) * 360))
        .collect::<Vec<_>>()
        .join("|");
    filters.push(format!(
        "{}xstack=inputs={}:layout={layout}:fill=black:shortest=0,fps=30,format=yuv420p[vout]",
        video_labels.join(""),
        videos.len()
    ));

    if !audios.is_empty() {
        let mut audio_labels = Vec::new();
        for (index, (input_index, _file)) in audios.iter().enumerate() {
            let label = format!("a{index}");
            filters.push(format!(
                "[{input_index}:a:0]asetpts=PTS-STARTPTS,aresample=48000,aformat=sample_fmts=fltp:channel_layouts=stereo[{label}]"
            ));
            audio_labels.push(format!("[{label}]"));
        }
        filters.push(format!(
            "{}amix=inputs={}:duration=longest:normalize=0[aout]",
            audio_labels.join(""),
            audios.len()
        ));
    }

    args.extend([
        "-filter_complex".into(),
        filters.join(";"),
        "-map".into(),
        "[vout]".into(),
    ]);
    if !audios.is_empty() {
        args.extend(["-map".into(), "[aout]".into()]);
    }
    args.extend([
        "-c:v".into(),
        "libx264".into(),
        "-preset".into(),
        "ultrafast".into(),
        "-crf".into(),
        "23".into(),
        "-c:a".into(),
        "aac".into(),
        "-movflags".into(),
        "+faststart".into(),
        "-progress".into(),
        "pipe:1".into(),
        "-nostats".into(),
        output.to_string_lossy().into_owned(),
    ]);
    log::debug!("Grid montage FFmpeg arguments: {args:?}");
    let mut child = Command::new("ffmpeg")
        .args(&args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| format!("Could not launch ffmpeg: {error}"))?;
    let stderr_pipe = child.stderr.take().expect("piped ffmpeg stderr");
    let stderr_reader = std::thread::spawn(move || {
        let mut captured = String::new();
        let _ = BufReader::new(stderr_pipe).read_to_string(&mut captured);
        captured
    });
    let stdout = child.stdout.take().expect("piped ffmpeg stdout");
    for line in BufReader::new(stdout).lines() {
        let line = line.map_err(|error| format!("Could not read ffmpeg progress: {error}"))?;
        if let Some(value) = line.strip_prefix("out_time_ms=")
            && let Ok(microseconds) = value.parse::<u64>()
        {
            report_progress(microseconds / 1000);
        }
    }
    let status = child
        .wait()
        .map_err(|error| format!("Could not wait for ffmpeg: {error}"))?;
    let stderr = stderr_reader.join().unwrap_or_default();
    if !status.success() {
        return Err(format!(
            "ffmpeg grid composition failed ({status}): {}",
            stderr
                .lines()
                .rev()
                .take(12)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect::<Vec<_>>()
                .join("\n")
        ));
    }
    if !output.exists()
        || output
            .metadata()
            .map(|metadata| metadata.len())
            .unwrap_or(0)
            == 0
    {
        return Err(format!("FFmpeg output is empty: {}", output.display()));
    }
    Ok(())
}

fn parse_timecode_ms(timecode: &str) -> Option<i64> {
    let [hours, minutes, seconds, frames] = timecode
        .split(':')
        .map(str::parse::<u64>)
        .collect::<Result<Vec<_>, _>>()
        .ok()?
        .try_into()
        .ok()?;
    if minutes >= 60 || seconds >= 60 || frames >= 30 {
        return None;
    }
    let frame_index = hours
        .saturating_mul(60 * 60 * 30)
        .saturating_add(minutes * 60 * 30)
        .saturating_add(seconds * 30)
        .saturating_add(frames);
    Some((frame_index.saturating_mul(1000) / 30).min(i64::MAX as u64) as i64)
}

fn file_timeline_start_ms(file: &crate::actions::recovery::RecordingFile) -> i64 {
    file.timecode_start
        .as_deref()
        .and_then(parse_timecode_ms)
        .unwrap_or(file.timeline_offset_ms)
}

fn file_media_origin_on_timeline_ms(file: &crate::actions::recovery::RecordingFile) -> i64 {
    if file.source_key.starts_with("jack_audio:")
        || file
            .original
            .extension()
            .is_some_and(|extension| extension == "wav")
    {
        // WAV starts with take time zero; the configured positive offset is its
        // timeline placement, not an offset already baked into the file. Seek
        // the WAV from the actual common timeline time, not common-minus-offset.
        0
    } else {
        file_timeline_start_ms(file)
    }
}

fn input_seek_ms(file: &crate::actions::recovery::RecordingFile, sync_origin_ms: i64) -> i64 {
    sync_origin_ms
        .saturating_sub(file_media_origin_on_timeline_ms(file))
        .max(0)
}

pub fn start(sources: &[Source], directory: PathBuf) -> Result<Session, String> {
    if sources.is_empty() {
        return Err("Grid test recording needs at least one active source".into());
    }
    if !sources.iter().any(|source| !source.is_audio) {
        return Err("Grid test recording needs at least one video source".into());
    }
    if Command::new("ffmpeg").arg("-version").output().is_err() {
        return Err("FFmpeg is required for grid-test montage composition".into());
    }
    fs::create_dir_all(&directory).map_err(|error| error.to_string())?;
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let recording_directory = directory.join(format!(".grid_test_{stamp}_sources"));
    fs::create_dir_all(&recording_directory).map_err(|error| error.to_string())?;
    let output = directory.join(format!("grid_test_{stamp}.mp4"));
    let recording_sources = sources
        .iter()
        .enumerate()
        .map(|(index, source)| recording::Source {
            key: source.key.clone(),
            file_stem: Some(format!("source_{index:02}")),
            pipeline: source.pipeline.clone(),
            tee: source
                .recording_tee
                .clone()
                .unwrap_or_else(|| source.tee.clone()),
            is_audio: source.is_audio,
            timeline_offset_ms: source.timeline_offset_ms,
            timecode_fps: source.timecode_fps,
            recording_video_format: source.video_format,
            native_scrcpy: source.native_scrcpy.clone(),
        })
        .collect::<Vec<_>>();
    let recording = recording::start(&recording_sources, recording_directory.clone())?;
    Ok(Session {
        recording: Some(recording),
        manifest: None,
        recording_directory,
        output,
        started: Instant::now(),
    })
}

pub fn prepare_finish(session: &mut Session) -> Result<Encoding, String> {
    if let Some(recording) = session.recording.as_mut() {
        recording::finish(recording)?;
        session.manifest = Some(recording.manifest().clone());
        session.recording = None;
    }
    let manifest = session
        .manifest
        .take()
        .ok_or_else(|| "Grid test recording is already finalized".to_string())?;
    let duration_ms = manifest
        .files
        .iter()
        .filter_map(|file| {
            let start = file.timecode_start.as_deref().and_then(parse_timecode_ms)?;
            let end = file.timecode_end.as_deref().and_then(parse_timecode_ms)?;
            Some(end.saturating_sub(start) as u64)
        })
        .max();
    Ok(Encoding {
        manifest,
        recording_directory: session.recording_directory.clone(),
        output: session.output.clone(),
        started: session.started,
        duration_ms,
    })
}

pub fn encode(encoding: Encoding, report_progress: impl FnMut(u64)) -> Result<PathBuf, String> {
    run_ffmpeg(&encoding.manifest, &encoding.output, report_progress)?;
    fs::remove_dir_all(&encoding.recording_directory).map_err(|error| {
        format!(
            "Grid montage was created at '{}', but temporary sources could not be removed: {error}",
            encoding.output.display()
        )
    })?;
    log::info!(
        "Grid montage saved in {:.2}s: {}",
        encoding.started.elapsed().as_secs_f64(),
        encoding.output.display()
    );
    Ok(encoding.output)
}

pub fn finish(session: &mut Session) -> Result<PathBuf, String> {
    let encoding = prepare_finish(session)?;
    encode(encoding, |_| {})
}

#[cfg(test)]
mod tests {
    use super::run_ffmpeg;
    use crate::actions::recovery::{RecordingFile, RecordingManifest};
    use std::{fs, path::PathBuf};

    #[test]
    fn ffmpeg_grid_seeks_inputs_to_common_timecode_origin_and_mixes_audio() {
        if std::process::Command::new("ffmpeg")
            .arg("-version")
            .output()
            .is_err()
        {
            return;
        }
        let directory = std::env::temp_dir().join(format!(
            "video-recorder-grid-ffmpeg-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&directory).unwrap();
        let first = directory.join("first.mkv");
        let second = directory.join("second.mkv");
        let audio = directory.join("audio.wav");
        for (path, color) in [(&first, "red"), (&second, "blue")] {
            let status = std::process::Command::new("ffmpeg")
                .args([
                    "-hide_banner",
                    "-loglevel",
                    "error",
                    "-y",
                    "-f",
                    "lavfi",
                    "-i",
                    &format!("color=c={color}:s=64x64:r=30:d=1"),
                    "-c:v",
                    "ffv1",
                ])
                .arg(path)
                .status()
                .unwrap();
            assert!(status.success());
        }
        let audio_status = std::process::Command::new("ffmpeg")
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:duration=1",
                "-c:a",
                "pcm_s16le",
            ])
            .arg(&audio)
            .status()
            .unwrap();
        assert!(audio_status.success());
        let manifest = RecordingManifest {
            version: 3,
            session_id: "grid-test".into(),
            status: "clean".into(),
            timeline_origin_offset_ms: 0,
            files: vec![
                test_file("v4l2:first", first, 0),
                test_file("v4l2:second", second, 500),
                test_file("jack_audio:default", audio, 250),
            ],
        };
        let manifest = RecordingManifest {
            files: manifest
                .files
                .into_iter()
                .map(|mut file| {
                    if file.source_key == "v4l2:second" {
                        file.timecode_start = Some("00:00:00:15".into());
                    }
                    file
                })
                .collect(),
            ..manifest
        };
        assert_eq!(super::input_seek_ms(&manifest.files[2], 500), 500);
        let output = directory.join("grid.mp4");
        run_ffmpeg(&manifest, &output, |_| {}).unwrap();
        assert!(output.metadata().unwrap().len() > 0);
        let tile_luma = |seconds: &str, x: &str| {
            let frame = std::process::Command::new("ffmpeg")
                .args(["-hide_banner", "-loglevel", "error", "-ss", seconds, "-i"])
                .arg(&output)
                .args([
                    "-vf",
                    &format!("crop=100:100:{x}:130,format=gray"),
                    "-frames:v",
                    "1",
                    "-f",
                    "rawvideo",
                    "-pix_fmt",
                    "gray",
                    "pipe:1",
                ])
                .output()
                .unwrap();
            assert!(frame.status.success());
            frame
                .stdout
                .iter()
                .map(|pixel| u64::from(*pixel))
                .sum::<u64>()
                / frame.stdout.len() as u64
        };
        assert!(
            tile_luma("0.2", "910") > 10,
            "blue tile should be visible from the common overlap start"
        );
        assert!(
            tile_luma("0.2", "100") > 40,
            "red input should be sought forward 500 ms and visible alongside blue"
        );
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn jack_offset_is_timeline_placement_not_wav_file_origin() {
        let wav = test_file("jack_audio:default", PathBuf::from("audio.wav"), 250);
        assert_eq!(super::file_timeline_start_ms(&wav), 250);
        assert_eq!(super::file_media_origin_on_timeline_ms(&wav), 0);
        assert_eq!(super::input_seek_ms(&wav, 500), 500);

        let video = test_file("v4l2:camera", PathBuf::from("camera.mov"), 250);
        assert_eq!(super::input_seek_ms(&video, 500), 250);
    }

    fn test_file(source_key: &str, path: PathBuf, offset: i64) -> RecordingFile {
        RecordingFile {
            source_key: source_key.into(),
            original: path,
            recovery: None,
            recovered: None,
            status: "clean".into(),
            error: None,
            source_offset_ms: offset,
            timeline_offset_ms: offset,
            timecode_start: None,
            timecode_end: None,
            timecode_rate: None,
            timecode_basis: None,
            drift_ppm: None,
            max_sync_residual_ns: None,
            drift_sample_count: 0,
            timecode_error: None,
            timecoded: None,
        }
    }
}
