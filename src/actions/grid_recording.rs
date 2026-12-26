use std::{
    fs,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
};

use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;

pub struct Source {
    pub key: String,
    pub pipeline: gst::Pipeline,
    pub tee: gst::Element,
    pub is_audio: bool,
    pub timeline_offset_ms: i64,
    pub source_clock: Option<gst::Clock>,
    pub source_base_time: Option<gst::ClockTime>,
}

struct Tap {
    key: String,
    pipeline: gst::Pipeline,
    tee: gst::Element,
    bin: gst::Bin,
    tee_pad: gst::Pad,
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

pub struct Session {
    pipeline: gst::Pipeline,
    taps: Vec<Tap>,
    file: PathBuf,
    started: std::time::Instant,
}

impl Session {
    pub fn file(&self) -> &Path {
        &self.file
    }
}

fn safe_name(value: &str) -> String {
    let name = value
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
                ch
            } else {
                '_'
            }
        })
        .collect::<String>();
    let name = name.trim_matches('_');
    if name.is_empty() {
        "source".into()
    } else {
        name.into()
    }
}

fn current_running_time_ns(clock: &gst::Clock, base_time: gst::ClockTime) -> u64 {
    clock.time().nseconds().saturating_sub(base_time.nseconds())
}

fn build_pipeline_description(video_count: usize, audio_count: usize, location: &str) -> String {
    let columns = (video_count as f64).sqrt().ceil() as usize;
    let rows = video_count.div_ceil(columns);
    let width = columns * 640;
    let height = rows * 360;
    let mut parts = Vec::new();
    parts.push(format!(
        "compositor name=grid background=black ! video/x-raw,width={width},height={height},framerate=30/1 ! videoconvert ! video/x-raw,format=I420,colorimetry=bt601,chroma-site=mpeg2,pixel-aspect-ratio=1/1 ! vp8enc deadline=1 cpu-used=8 target-bitrate=5000000 ! queue ! mux."
    ));
    if audio_count > 0 {
        parts.push("audiomixer name=mix ! audioconvert ! audioresample ! audio/x-raw,format=S16LE,rate=48000,channels=2 ! flacenc ! queue ! mux.".to_string());
    }
    for index in 0..video_count {
        parts.push(format!(
            "appsrc name=video_src_{index} is-live=true format=time do-timestamp=false block=false caps=video/x-raw,format=RGBA ! queue ! videoconvert ! videoscale ! video/x-raw,width=640,height=360,pixel-aspect-ratio=1/1 ! grid."
        ));
    }
    for index in 0..audio_count {
        parts.push(format!(
            "appsrc name=audio_src_{index} is-live=true format=time do-timestamp=false block=false caps=audio/x-raw,format=F32LE,layout=interleaved,channels=1,rate=48000 ! queue ! audioconvert ! audioresample ! audio/x-raw,format=S16LE,rate=48000,channels=2 ! mix."
        ));
    }
    parts.push(format!(
        "matroskamux name=mux ! filesink location=\"{location}\""
    ));
    parts.join(" ")
}

fn configure_grid_layout(pipeline: &gst::Pipeline, video_count: usize) -> Result<(), String> {
    let columns = (video_count as f64).sqrt().ceil() as usize;
    let compositor = pipeline
        .by_name("grid")
        .ok_or_else(|| "Grid compositor is missing".to_string())?;
    let sink_pads = compositor.sink_pads();
    for index in 0..video_count {
        let pad_name = format!("sink_{index}");
        let pad = sink_pads
            .iter()
            .find(|pad| pad.name() == pad_name)
            .ok_or_else(|| format!("Grid compositor request pad '{pad_name}' is missing"))?;
        pad.set_property("xpos", (index % columns * 640) as i32);
        pad.set_property("ypos", (index / columns * 360) as i32);
    }
    Ok(())
}

fn attach_tap(
    source: &Source,
    appsrc: gst_app::AppSrc,
    start_running_time_ns: u64,
    clock: gst::Clock,
    shared_base_time: gst::ClockTime,
    source_clock: Option<gst::Clock>,
    source_base_time: Option<gst::ClockTime>,
) -> Result<Tap, String> {
    let bin = gst::parse::bin_from_description(
        "queue leaky=downstream max-size-buffers=2 max-size-bytes=0 max-size-time=0 ! appsink name=grid_tap sync=false max-buffers=2 drop=true",
        true,
    )
    .map_err(|error| error.to_string())?;
    source
        .pipeline
        .add(&bin)
        .map_err(|error| format!("Could not add grid tap: {error}"))?;
    let tee_pad = source
        .tee
        .request_pad_simple("src_%u")
        .ok_or_else(|| "No tee source pad available for grid tap".to_string())?;
    let sink_pad = bin
        .static_pad("sink")
        .ok_or_else(|| "Grid tap has no sink pad".to_string())?;
    if let Err(error) = tee_pad.link(&sink_pad) {
        source.tee.release_request_pad(&tee_pad);
        let _ = source.pipeline.remove(&bin);
        return Err(format!("Could not link grid tap: {error:?}"));
    }
    if let Err(error) = bin.sync_state_with_parent() {
        let _ = tee_pad.unlink(&sink_pad);
        source.tee.release_request_pad(&tee_pad);
        let _ = bin.set_state(gst::State::Null);
        let _ = source.pipeline.remove(&bin);
        return Err(format!("Could not start grid tap: {error}"));
    }
    let appsink = bin
        .by_name("grid_tap")
        .ok_or_else(|| "Grid tap appsink is missing".to_string())?
        .downcast::<gst_app::AppSink>()
        .map_err(|_| "Grid tap element is not an appsink".to_string())?;
    let stop = Arc::new(AtomicBool::new(false));
    let worker_stop = stop.clone();
    let key = source.key.clone();
    log::info!(
        "Attaching grid tap for '{}' (audio={}, tee='{}', caps={:?}, source offset={}ms, source clock={:?}, base time={:?})",
        source.key,
        source.is_audio,
        source.tee.name(),
        source
            .tee
            .static_pad("sink")
            .and_then(|pad| pad.current_caps()),
        source.timeline_offset_ms,
        source.source_clock.as_ref().map(|clock| clock.name()),
        source.source_base_time
    );
    let worker_key = key.clone();
    let is_audio = source.is_audio;
    let worker = thread::Builder::new()
        .name(format!("grid-tap-{}", safe_name(&key)))
        .spawn(move || {
            let mut pushed_samples = 0_u64;
            let mut last_sample_log = std::time::Instant::now();
            let mut clock_domain_offset_ns = None;
            let mut last_caps = None::<String>;
            let has_independent_clock = source_clock
                .as_ref()
                .is_some_and(|source_clock| source_clock.name() != clock.name());
            loop {
                let Some(sample) = appsink.try_pull_sample(gst::ClockTime::from_mseconds(100))
                else {
                    if last_sample_log.elapsed() >= std::time::Duration::from_secs(5) {
                        log::warn!(
                            "Grid tap '{}' received no sample for {:.1}s",
                            worker_key,
                            last_sample_log.elapsed().as_secs_f64()
                        );
                        last_sample_log = std::time::Instant::now();
                    }
                    if worker_stop.load(Ordering::Acquire) {
                        break;
                    }
                    continue;
                };
                let Some(caps) = sample.caps() else {
                    log::warn!("Grid tap '{}' received a sample without caps", worker_key);
                    continue;
                };
                let caps_key = caps.to_string();
                if last_caps.as_ref() != Some(&caps_key) {
                    appsrc.set_caps(Some(&caps.to_owned()));
                    last_caps = Some(caps_key);
                    log::info!("Grid tap '{}' negotiated appsrc caps: {caps:?}", worker_key);
                }
                let Some(mut buffer) = sample.buffer_owned() else {
                    log::warn!("Grid tap '{}' received a sample without a buffer", worker_key);
                    continue;
                };
                let Some(pts) = buffer.pts() else {
                    log::warn!("Grid tap '{}' received a buffer without PTS", worker_key);
                    continue;
                };
                let Some(segment) = sample.segment() else {
                    log::warn!("Grid tap '{}' received a buffer without a segment", worker_key);
                    continue;
                };
                let running_time_ns = match segment.to_running_time(pts) {
                    gst::GenericFormattedValue::Time(Some(time)) => time.nseconds(),
                    _ => {
                        log::warn!("Grid tap '{}' could not convert PTS to running time", worker_key);
                        continue;
                    }
                };
                // Capture tees carry the same timestamp offset used by the
                // production recording path. Preserve that running time rather
                // than re-anchoring every source on its first delivered frame:
                // doing so makes startup/queue latency look like sync error.
                // JACK can expose an independent audio clock, so bridge only
                // that clock domain to the shared session clock at first sample.
                let mapped_running_time_ns = if has_independent_clock {
                    let clock_domain_offset = *clock_domain_offset_ns.get_or_insert_with(|| {
                        let source_running_now = source_clock
                            .as_ref()
                            .zip(source_base_time)
                            .map(|(source_clock, base_time)| {
                                current_running_time_ns(source_clock, base_time)
                            })
                            .unwrap_or_else(|| {
                                current_running_time_ns(&clock, shared_base_time)
                            });
                        i128::from(current_running_time_ns(&clock, shared_base_time))
                            .saturating_sub(i128::from(source_running_now))
                    });
                    i128::from(running_time_ns).saturating_add(clock_domain_offset)
                } else {
                    i128::from(running_time_ns)
                };
                // The source offset is already present on the tee's timestamps.
                let adjusted_time = mapped_running_time_ns
                    .saturating_sub(i128::from(start_running_time_ns));
                if adjusted_time < 0 {
                    continue;
                }
                let relative_pts = adjusted_time.min(u64::MAX as i128) as u64;
                {
                    let buffer = buffer.make_mut();
                    buffer.set_pts(gst::ClockTime::from_nseconds(relative_pts));
                    if let Some(dts) = buffer.dts() {
                        let dts_running_time_ns = if has_independent_clock {
                            i128::from(dts.nseconds()).saturating_add(
                                clock_domain_offset_ns.unwrap_or_default(),
                            )
                        } else {
                            i128::from(dts.nseconds())
                        };
                        let dts_adjusted = dts_running_time_ns
                            .saturating_sub(i128::from(start_running_time_ns))
                            .max(0)
                            .min(u64::MAX as i128) as u64;
                        buffer.set_dts(gst::ClockTime::from_nseconds(dts_adjusted));
                    }
                }
                let audio_level = if is_audio {
                    buffer
                        .map_readable()
                        .map(|bytes| crate::sources::jack::rms_level(bytes.as_slice()))
                        .unwrap_or(0.0)
                } else {
                    0.0
                };
                if let Err(error) = appsrc.push_buffer(buffer) {
                    if !worker_stop.load(Ordering::Acquire) {
                        log::error!("Grid tap '{}' appsrc push failed: {error}", worker_key);
                    }
                    break;
                }
                pushed_samples += 1;
                if pushed_samples == 1 || last_sample_log.elapsed() >= std::time::Duration::from_secs(5) {
                    log::info!(
                        "Grid tap '{}' pushed {} sample(s); caps={caps:?}, source running time={:.3}s, mapped session PTS={:.3}s, clock mapping={}, audio RMS={:.5}",
                        worker_key,
                        pushed_samples,
                        running_time_ns as f64 / 1_000_000_000.0,
                        relative_pts as f64 / 1_000_000_000.0,
                        if has_independent_clock { "host-anchored" } else { "shared-clock" },
                        audio_level
                    );
                    last_sample_log = std::time::Instant::now();
                }
            }
            log::info!("Grid tap '{}' stopped after pushing {pushed_samples} sample(s)", worker_key);
            if let Err(error) = appsrc.end_of_stream() {
                log::debug!("Grid test appsrc EOS for '{worker_key}': {error}");
            }
        })
        .map_err(|error| {
            if tee_pad.is_linked() {
                let _ = tee_pad.unlink(&sink_pad);
            }
            source.tee.release_request_pad(&tee_pad);
            let _ = bin.set_state(gst::State::Null);
            let _ = source.pipeline.remove(&bin);
            format!("Could not start grid bridge thread: {error}")
        })?;
    Ok(Tap {
        key,
        pipeline: source.pipeline.clone(),
        tee: source.tee.clone(),
        bin,
        tee_pad,
        stop,
        worker: Some(worker),
    })
}

fn detach_tap(mut tap: Tap) {
    log::info!("Detaching grid tap for '{}'", tap.key);
    tap.stop.store(true, Ordering::Release);
    let (idle_tx, idle_rx) = std::sync::mpsc::channel();
    let idle_probe = tap.tee_pad.add_probe(gst::PadProbeType::IDLE, move |_, _| {
        let _ = idle_tx.send(());
        gst::PadProbeReturn::Ok
    });
    if idle_probe.is_some()
        && idle_rx
            .recv_timeout(std::time::Duration::from_secs(3))
            .is_err()
    {
        log::warn!(
            "Timed out waiting for grid tap '{}' to become idle",
            tap.key
        );
    }
    if let Some(sink_pad) = tap.bin.static_pad("sink")
        && tap.tee_pad.is_linked()
    {
        if let Err(error) = tap.tee_pad.unlink(&sink_pad) {
            log::warn!("Could not unlink grid tap '{}' tee pad: {error:?}", tap.key);
        }
    }
    tap.tee.release_request_pad(&tap.tee_pad);
    if let Some(probe) = idle_probe {
        tap.tee_pad.remove_probe(probe);
    }
    if let Some(worker) = tap.worker.take()
        && worker.join().is_err()
    {
        log::warn!("Grid bridge thread panicked during shutdown");
    }
    if let Err(error) = tap.bin.set_state(gst::State::Null) {
        log::warn!("Could not stop grid tap: {error}");
    }
    if let Err(error) = tap.pipeline.remove(&tap.bin) {
        log::warn!("Could not remove grid tap '{}': {error}", tap.key);
    }
    log::info!("Detached grid tap for '{}'", tap.key);
}

pub fn start(
    sources: &[Source],
    directory: PathBuf,
    clock: &gst::Clock,
    shared_base_time: gst::ClockTime,
) -> Result<Session, String> {
    let video_count = sources.iter().filter(|source| !source.is_audio).count();
    let audio_count = sources.len() - video_count;
    if sources.is_empty() {
        return Err("Grid test recording needs at least one active source".into());
    }
    if video_count == 0 {
        return Err("Grid test recording needs at least one video source".into());
    }
    fs::create_dir_all(&directory).map_err(|error| error.to_string())?;
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let file = directory.join(format!("grid_test_{stamp}.mkv"));
    let location = file
        .to_string_lossy()
        .replace('\\', "\\\\")
        .replace('"', "\\\"");
    let description = build_pipeline_description(video_count, audio_count, &location);
    log::debug!("Grid test pipeline: {description}");
    let pipeline = gst::parse::launch(&description)
        .map_err(|error| format!("Could not create grid test pipeline: {error}"))?
        .downcast::<gst::Pipeline>()
        .map_err(|_| "Grid test description did not create a pipeline".to_string())?;
    configure_grid_layout(&pipeline, video_count)?;
    pipeline
        .set_clock(Some(clock))
        .map_err(|error| format!("Could not assign the shared clock: {error}"))?;
    pipeline.set_start_time(gst::ClockTime::NONE);
    let grid_base_time = clock.time();
    pipeline.set_base_time(grid_base_time);
    let mut video_srcs = Vec::new();
    let mut audio_srcs = Vec::new();
    for index in 0..video_count {
        video_srcs.push(
            pipeline
                .by_name(&format!("video_src_{index}"))
                .ok_or_else(|| format!("Grid video appsrc {index} is missing"))?
                .downcast::<gst_app::AppSrc>()
                .map_err(|_| "Grid video input is not an appsrc".to_string())?,
        );
    }
    for index in 0..audio_count {
        audio_srcs.push(
            pipeline
                .by_name(&format!("audio_src_{index}"))
                .ok_or_else(|| format!("Grid audio appsrc {index} is missing"))?
                .downcast::<gst_app::AppSrc>()
                .map_err(|_| "Grid audio input is not an appsrc".to_string())?,
        );
    }
    let mut video_index = 0;
    let mut audio_index = 0;
    for source in sources {
        let appsrc = if source.is_audio {
            let appsrc = &audio_srcs[audio_index];
            audio_index += 1;
            appsrc
        } else {
            let appsrc = &video_srcs[video_index];
            video_index += 1;
            appsrc
        };
        let caps = if source.is_audio {
            source
                .tee
                .static_pad("sink")
                .and_then(|pad| pad.current_caps())
                .unwrap_or_else(|| {
                    gst::Caps::builder("audio/x-raw")
                        .field("format", "F32LE")
                        .field("layout", "interleaved")
                        .field("layout", "interleaved")
                        .field("channels", 1i32)
                        .field("rate", 48_000i32)
                        .build()
                })
        } else {
            source
                .tee
                .static_pad("sink")
                .and_then(|pad| pad.current_caps())
                .unwrap_or_else(|| {
                    gst::Caps::builder("video/x-raw")
                        .field("format", "RGBA")
                        .build()
                })
        };
        appsrc.set_caps(Some(&caps));
    }
    pipeline
        .set_state(gst::State::Playing)
        .map_err(|error| format!("Could not start grid test pipeline: {error}"))?;
    log::info!("Started grid test pipeline for '{}'", file.display());
    let start_running_time_ns = current_running_time_ns(clock, shared_base_time);
    let mut taps = Vec::new();
    let mut video_index = 0;
    let mut audio_index = 0;
    for source in sources {
        let appsrc = if source.is_audio {
            let appsrc = audio_srcs[audio_index].clone();
            audio_index += 1;
            appsrc
        } else {
            let appsrc = video_srcs[video_index].clone();
            video_index += 1;
            appsrc
        };
        match attach_tap(
            source,
            appsrc,
            start_running_time_ns,
            clock.clone(),
            shared_base_time,
            source.source_clock.clone(),
            source.source_base_time,
        ) {
            Ok(tap) => taps.push(tap),
            Err(error) => {
                for tap in taps {
                    detach_tap(tap);
                }
                let _ = pipeline.set_state(gst::State::Null);
                return Err(error);
            }
        }
    }
    Ok(Session {
        pipeline,
        taps,
        file,
        started: std::time::Instant::now(),
    })
}

pub fn finish(session: &mut Session) -> Result<PathBuf, String> {
    log::info!("Stopping grid test recording");
    for tap in std::mem::take(&mut session.taps) {
        detach_tap(tap);
    }
    let bus = session
        .pipeline
        .bus()
        .ok_or_else(|| "Grid test pipeline has no bus".to_string())?;
    let message = bus.timed_pop_filtered(
        Some(gst::ClockTime::from_seconds(10)),
        &[gst::MessageType::Eos, gst::MessageType::Error],
    );
    let result = match message {
        Some(message) if message.type_() == gst::MessageType::Eos => Ok(()),
        Some(message) => Err(match message.view() {
            gst::MessageView::Error(error) => {
                format!(
                    "Grid test pipeline failed: {} ({:?})",
                    error.error(),
                    error.debug()
                )
            }
            _ => "Grid test pipeline failed before EOS".into(),
        }),
        None => Err("Timed out waiting for grid test file finalization".into()),
    };
    result?;
    let _ = session.pipeline.set_state(gst::State::Null);
    if !session.file.exists()
        || session
            .file
            .metadata()
            .map(|metadata| metadata.len())
            .unwrap_or(0)
            == 0
    {
        return Err(format!(
            "Grid test output is empty: {}",
            session.file.display()
        ));
    }
    log::info!(
        "Grid test saved in {:.2}s: {}",
        session.started.elapsed().as_secs_f64(),
        session.file.display()
    );
    Ok(session.file.clone())
}

#[cfg(test)]
mod tests {
    use super::{Source, build_pipeline_description, configure_grid_layout, finish, start};
    use gstreamer as gst;
    use gstreamer::prelude::*;

    #[test]
    fn grid_pipeline_contains_compositor_audio_mix_and_matroska_mux() {
        let description = build_pipeline_description(3, 1, "/tmp/grid.mkv");
        assert!(description.contains("compositor name=grid"));
        assert!(description.contains("audiomixer name=mix"));
        assert!(description.contains("flacenc"));
        assert!(description.contains("matroskamux name=mux"));
        assert!(description.contains("colorimetry=bt601"));
        assert!(description.contains("format=S16LE,rate=48000,channels=2 ! mix."));
        assert!(description.contains("video_src_2"));
        assert!(description.contains("audio_src_0"));
    }

    #[test]
    fn grid_layout_scales_to_power_of_two_columns() {
        let three_video = build_pipeline_description(3, 0, "/tmp/grid.mkv");
        assert!(three_video.contains("width=1280,height=720"));
        let four_video = build_pipeline_description(4, 0, "/tmp/grid.mkv");
        assert!(four_video.contains("width=1280,height=720"));
    }

    #[test]
    fn grid_pipeline_description_parses_with_video_and_audio_inputs() {
        gst::init().expect("GStreamer should initialize");
        if gst::ElementFactory::find("jpegenc").is_none()
            || gst::ElementFactory::find("flacenc").is_none()
        {
            return;
        }
        let description = build_pipeline_description(2, 1, "/tmp/grid-parse-test.mkv");
        let pipeline = gst::parse::launch(&description)
            .expect("grid video/audio pipeline should parse")
            .downcast::<gst::Pipeline>()
            .expect("grid description should create a pipeline");
        assert_eq!(
            pipeline
                .by_name("grid")
                .expect("compositor exists")
                .sink_pads()
                .len(),
            2
        );
        configure_grid_layout(&pipeline, 2).expect("request pad positions should be configurable");
    }

    #[test]
    fn grid_records_encoded_android_video_and_jack_audio_taps() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        gst::init().expect("GStreamer should initialize");
        let video = gst::parse::launch(
            "videotestsrc is-live=true ! video/x-raw,width=64,height=64,framerate=30/1 ! tee name=capture_tee capture_tee. ! queue ! fakesink sync=false",
        )
        .unwrap()
        .downcast::<gst::Pipeline>()
        .unwrap();
        let audio = gst::parse::launch(
            "audiotestsrc is-live=true wave=silence ! audioconvert ! audioresample ! audio/x-raw,format=F32LE,layout=interleaved,channels=1,rate=48000 ! tee name=capture_tee capture_tee. ! queue ! fakesink sync=false",
        )
        .unwrap()
        .downcast::<gst::Pipeline>()
        .unwrap();
        for pipeline in [&video, &audio] {
            pipeline.set_state(gst::State::Playing).unwrap();
            let (result, state, _) = pipeline.state(gst::ClockTime::from_seconds(5));
            result.unwrap();
            assert_eq!(state, gst::State::Playing);
        }
        let video_count = Arc::new(AtomicUsize::new(0));
        let video_observed = video_count.clone();
        video
            .by_name("capture_tee")
            .unwrap()
            .static_pad("sink")
            .unwrap()
            .add_probe(gst::PadProbeType::BUFFER, move |_, _| {
                video_observed.fetch_add(1, Ordering::Relaxed);
                gst::PadProbeReturn::Ok
            });
        let audio_count = Arc::new(AtomicUsize::new(0));
        let audio_observed = audio_count.clone();
        audio
            .by_name("capture_tee")
            .unwrap()
            .static_pad("sink")
            .unwrap()
            .add_probe(gst::PadProbeType::BUFFER, move |_, _| {
                audio_observed.fetch_add(1, Ordering::Relaxed);
                gst::PadProbeReturn::Ok
            });
        let clock = video.clock().expect("source pipeline clock");
        let base_time = video.base_time().expect("source pipeline base time");
        let sources = [
            Source {
                key: "decoded-android-video:test-device".into(),
                pipeline: video.clone(),
                tee: video.by_name("capture_tee").unwrap(),
                is_audio: false,
                timeline_offset_ms: 0,
                source_clock: video.clock(),
                source_base_time: video.base_time(),
            },
            Source {
                key: "jack_audio:default".into(),
                pipeline: audio.clone(),
                tee: audio.by_name("capture_tee").unwrap(),
                is_audio: true,
                timeline_offset_ms: 0,
                source_clock: audio.clock(),
                source_base_time: audio.base_time(),
            },
        ];
        let directory = std::env::temp_dir().join(format!(
            "video-recorder-grid-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let mut session = start(&sources, directory.clone(), &clock, base_time).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(500));
        finish(&mut session).unwrap();
        assert!(video_count.load(Ordering::Relaxed) > 0);
        assert!(audio_count.load(Ordering::Relaxed) > 0);
        video.set_state(gst::State::Null).unwrap();
        audio.set_state(gst::State::Null).unwrap();
        std::fs::remove_dir_all(directory).unwrap();
    }
}
