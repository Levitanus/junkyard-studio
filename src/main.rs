#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

use std::{
    cell::RefCell,
    process::Command,
    rc::Rc,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

use gst::prelude::{
    Cast as GstCast, ClockExt, DeviceExt, DeviceMonitorExt, DeviceMonitorExtManual, ElementExt,
    GstBinExt,
};
use gstreamer as gst;
use gstreamer::MessageView;
use gstreamer_app as gst_app;
use gtk4::{
    Application, ApplicationWindow, Box as GtkBox, Button, DropDown, Frame, Label, Orientation,
    Picture, ProgressBar, ScrolledWindow, StringList, gdk, glib, prelude::*,
};

const APP_ID: &str = "dev.video-recorder.VideoRecorder";

#[derive(Clone)]
enum SourceKind {
    Camera { path: String, name: String },
    Unavailable { name: String },
    Screen,
    JackAudio,
}

impl SourceKind {
    fn label(&self) -> String {
        match self {
            Self::Camera { name, .. } => name.clone(),
            Self::Unavailable { name } => name.clone(),
            Self::Screen => "Screen capture (X11)".into(),
            Self::JackAudio => "JACK audio input".into(),
        }
    }

    fn key(&self) -> String {
        match self {
            Self::Camera { path, .. } => format!("camera:{path}"),
            Self::Unavailable { name } => format!("unavailable:{name}"),
            Self::Screen => "screen".into(),
            Self::JackAudio => "jack-audio".into(),
        }
    }
}

struct PreviewFrame {
    width: i32,
    height: i32,
    rgba: Vec<u8>,
}

struct SourceUpdate {
    frame: Option<PreviewFrame>,
    pts_ns: Option<u64>,
    running_time_ns: Option<u64>,
    level: Option<f64>,
    status: String,
}

struct SourceTile {
    key: String,
    stop: Arc<AtomicBool>,
    worker: JoinHandle<()>,
    pipeline: gst::Pipeline,
    latest: Arc<Mutex<Option<SourceUpdate>>>,
    picture: Option<Picture>,
    status: Label,
    timeline: Label,
    meter: Option<ProgressBar>,
    frame: Frame,
}

fn main() -> glib::ExitCode {
    if let Err(error) = gst::init() {
        eprintln!("Could not initialize GStreamer: {error}");
        return glib::ExitCode::FAILURE;
    }

    let app = Application::builder().application_id(APP_ID).build();
    app.connect_activate(build_ui);
    app.run()
}

fn build_ui(app: &Application) {
    let window = ApplicationWindow::builder()
        .application(app)
        .title("Video Recorder — Source Monitor")
        .default_width(1440)
        .default_height(900)
        .build();

    let root = GtkBox::new(Orientation::Vertical, 12);
    root.set_margin_top(16);
    root.set_margin_bottom(16);
    root.set_margin_start(16);
    root.set_margin_end(16);

    let header = GtkBox::new(Orientation::Horizontal, 12);
    let title = Label::new(Some("Source Monitor"));
    title.add_css_class("title-1");
    title.set_halign(gtk4::Align::Start);
    let phase = Label::new(Some("SETUP · MONITOR ONLY"));
    phase.add_css_class("success");
    phase.set_halign(gtk4::Align::End);
    phase.set_hexpand(true);
    header.append(&title);
    header.append(&phase);
    root.append(&header);

    let hint = Label::new(Some(
        "Check framing and signal health before recording. Monitor mode creates no recording files.",
    ));
    hint.set_halign(gtk4::Align::Start);
    hint.add_css_class("dim-label");
    root.append(&hint);

    let available_sources = Rc::new(RefCell::new(discover_sources()));
    let source_labels = available_sources
        .borrow()
        .iter()
        .map(SourceKind::label)
        .collect::<Vec<_>>();
    let source_string_refs = source_labels.iter().map(String::as_str).collect::<Vec<_>>();
    let source_model = StringList::new(&source_string_refs);
    let selector = DropDown::new(Some(source_model.clone()), None::<gtk4::Expression>);
    selector.set_hexpand(true);

    let add_button = Button::with_label("Add source");
    let refresh_button = Button::with_label("Refresh sources");
    let remove_button = Button::with_label("Remove last");
    let arm_button = Button::with_label("Start recording");
    arm_button.set_sensitive(false);
    arm_button.set_tooltip_text(Some(
        "Recording is intentionally unavailable in this monitor-only sprint milestone.",
    ));

    let toolbar = GtkBox::new(Orientation::Horizontal, 8);
    toolbar.append(&selector);
    toolbar.append(&refresh_button);
    toolbar.append(&add_button);
    toolbar.append(&remove_button);
    toolbar.append(&arm_button);
    root.append(&toolbar);

    let overview = Label::new(Some("Waiting for sources…"));
    overview.set_halign(gtk4::Align::Start);
    overview.add_css_class("dim-label");
    root.append(&overview);

    let grid = gtk4::Grid::builder()
        .column_spacing(12)
        .row_spacing(12)
        .column_homogeneous(true)
        .row_homogeneous(true)
        .hexpand(true)
        .vexpand(true)
        .build();
    let scroll = ScrolledWindow::builder()
        .child(&grid)
        .hexpand(true)
        .vexpand(true)
        .build();
    root.append(&scroll);
    window.set_child(Some(&root));

    let tiles: Rc<RefCell<Vec<SourceTile>>> = Rc::new(RefCell::new(Vec::new()));
    let clock = gst::SystemClock::obtain().upcast::<gst::Clock>();
    let shared_base_time = clock.time();

    {
        let tiles = tiles.clone();
        let grid = grid.clone();
        let sources = available_sources.clone();
        let clock = clock.clone();
        let overview = overview.clone();
        add_button.connect_clicked(move |_| {
            let index = selector.selected() as usize;
            let Some(source) = sources.borrow().get(index).cloned() else {
                return;
            };
            if tiles.borrow().iter().any(|tile| tile.key == source.key()) {
                overview.set_text("That source is already in the monitor.");
                return;
            }

            match start_source(source, &clock, shared_base_time) {
                Ok(tile) => {
                    let position = tiles.borrow().len();
                    let col = (position % 2) as i32;
                    let row = (position / 2) as i32;
                    grid.attach(&tile.source_tile.frame, col, row, 1, 1);
                    tiles.borrow_mut().push(tile.source_tile);
                    grid.show();
                    overview.set_text(
                        "Sources share one GStreamer clock and base time; PTS is shown per stream.",
                    );
                }
                Err(error) => overview.set_text(&format!("Could not start source: {error}")),
            }
        });
    }

    {
        let tiles = tiles.clone();
        let grid = grid.clone();
        let overview = overview.clone();
        remove_button.connect_clicked(move |_| {
            let mut tiles = tiles.borrow_mut();
            if let Some(tile) = tiles.pop() {
                tile.stop.store(true, Ordering::Relaxed);
                let _ = tile.pipeline.set_state(gst::State::Null);
                let _ = tile.worker.join();
                overview.set_text("Removed the most recently added source.");
                rebuild_grid(&grid, &tiles);
            }
        });
    }

    {
        let tiles = tiles.clone();
        let overview = overview.clone();
        let start = std::time::Instant::now();
        glib::timeout_add_local(Duration::from_millis(33), move || {
            let mut statuses = Vec::new();
            for tile in tiles.borrow_mut().iter_mut() {
                if let Ok(mut latest) = tile.latest.lock()
                    && let Some(update) = latest.take()
                {
                    tile.status.set_text(&update.status);
                    if let Some(frame) = update.frame {
                        let texture = gdk::MemoryTexture::new(
                            frame.width,
                            frame.height,
                            gdk::MemoryFormat::R8g8b8a8,
                            &glib::Bytes::from_owned(frame.rgba),
                            frame.width as usize * 4,
                        );
                        if let Some(picture) = &tile.picture {
                            picture.set_paintable(Some(&texture));
                        }
                    }
                    let pts = update
                        .pts_ns
                        .map(|ns| format!("PTS {:.3}s", ns as f64 / 1_000_000_000.0))
                        .unwrap_or_else(|| "PTS unavailable".into());
                    let running_time = update
                        .running_time_ns
                        .map(|ns| format!("session {:.3}s", ns as f64 / 1_000_000_000.0))
                        .unwrap_or_else(|| "session time unavailable".into());
                    tile.timeline.set_text(&format!("{running_time} · {pts}"));
                    if let (Some(meter), Some(level)) = (&tile.meter, update.level) {
                        meter.set_fraction(level.clamp(0.0, 1.0));
                        meter.set_text(Some(&format!("Input level · {:.0}%", level * 100.0)));
                    }
                }
                statuses.push(tile.status.text().to_string());
            }
            let elapsed = start.elapsed().as_secs_f64();
            if statuses.is_empty() {
                overview.set_text(
                    "No sources in monitor. Select a camera, X11 screen, or JACK input above.",
                );
            } else {
                overview.set_text(&format!(
                    "Session clock {:.1}s · {} source(s) · {}",
                    elapsed,
                    statuses.len(),
                    statuses.join("  |  ")
                ));
            }
            glib::ControlFlow::Continue
        });
    }

    {
        let sources = available_sources.clone();
        let source_model = source_model.clone();
        let overview = overview.clone();
        refresh_button.connect_clicked(move |_| {
            let updated = discover_sources();
            source_model.splice(0, source_model.n_items(), &[]);
            for source in &updated {
                source_model.append(&source.label());
            }
            *sources.borrow_mut() = updated;
            overview.set_text("Source list refreshed. Existing previews keep running.");
        });
    }

    window.connect_close_request({
        let tiles = tiles.clone();
        move |_| {
            for tile in tiles.borrow().iter() {
                tile.stop.store(true, Ordering::Relaxed);
                let _ = tile.pipeline.set_state(gst::State::Null);
            }
            for tile in tiles.borrow_mut().drain(..) {
                let _ = tile.worker.join();
            }
            glib::Propagation::Proceed
        }
    });

    window.present();
}

struct StartedTile {
    source_tile: SourceTile,
}

fn start_source(
    source: SourceKind,
    clock: &gst::Clock,
    shared_base_time: gst::ClockTime,
) -> Result<StartedTile, String> {
    let label = source.label();
    let key = source.key();
    let (description, is_audio) = match &source {
        SourceKind::Camera { path, .. } => (
            format!(
                "v4l2src device=\"{}\" ! decodebin ! videoconvert ! video/x-raw,format=RGBA ! appsink name=preview_sink max-buffers=1 drop=true sync=true",
                gst_quote(path)
            ),
            false,
        ),
        SourceKind::Unavailable { name } => return Err(format!("{name} is discoverable but its capture adapter is not implemented yet")),
        SourceKind::Screen => (
            "ximagesrc use-damage=false show-pointer=true ! videoconvert ! video/x-raw,format=RGBA,framerate=30/1 ! appsink name=preview_sink max-buffers=1 drop=true sync=true".into(),
            false,
        ),
        SourceKind::JackAudio => (
            "jackaudiosrc connect=auto do-timestamp=true ! audioconvert ! audioresample ! audio/x-raw,format=F32LE,channels=1,rate=48000 ! appsink name=audio_sink max-buffers=4 drop=true sync=true".into(),
            true,
        ),
    };

    let element = gst::parse::launch(&description).map_err(|error| error.to_string())?;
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
    if pipeline.set_state(gst::State::Playing).is_err() {
        return Err(format!("{} failed to enter PLAYING", label));
    }

    let latest = Arc::new(Mutex::new(Some(SourceUpdate {
        frame: None,
        pts_ns: None,
        running_time_ns: None,
        level: None,
        status: "Starting…".into(),
    })));
    let stop = Arc::new(AtomicBool::new(false));
    let worker_latest = latest.clone();
    let worker_stop = stop.clone();
    let worker_pipeline = pipeline.clone();
    let worker_label = label.clone();
    let worker = thread::Builder::new()
        .name(format!("source-{}", key.replace([':', '/'], "-")))
        .spawn(move || {
            let mut last_frame = std::time::Instant::now();
            while !worker_stop.load(Ordering::Relaxed) {
                if let Some(sample) = sink.try_pull_sample(gst::ClockTime::from_mseconds(100)) {
                    last_frame = std::time::Instant::now();
                    let Some(buffer) = sample.buffer() else {
                        continue;
                    };
                    let pts_ns = buffer.pts().map(gst::ClockTime::nseconds);
                    let running_time_ns = sample.segment().and_then(|segment| {
                        match segment.to_running_time_full(buffer.pts()?) {
                            gst::GenericSignedFormattedValue::Time(Some(
                                gst::Signed::Positive(time),
                            )) => Some(time.nseconds()),
                            _ => None,
                        }
                    });
                    if is_audio {
                        let level = buffer
                            .map_readable()
                            .map(|map| rms_level(map.as_slice()))
                            .unwrap_or(0.0);
                        set_update(
                            &worker_latest,
                            SourceUpdate {
                                frame: None,
                                pts_ns,
                                running_time_ns,
                                level: Some(level),
                                status: format!("Live · {}", worker_label),
                            },
                        );
                    } else if let (Some(caps), Ok(map)) = (sample.caps(), buffer.map_readable()) {
                        let Some(info) = caps.structure(0) else {
                            continue;
                        };
                        let (Ok(width), Ok(height)) =
                            (info.get::<i32>("width"), info.get::<i32>("height"))
                        else {
                            continue;
                        };
                        set_update(
                            &worker_latest,
                            SourceUpdate {
                                frame: Some(PreviewFrame {
                                    width,
                                    height,
                                    rgba: map.as_slice().to_vec(),
                                }),
                                pts_ns,
                                running_time_ns,
                                level: None,
                                status: format!("Live · {width}×{height}"),
                            },
                        );
                    }
                } else if last_frame.elapsed() > Duration::from_secs(5) {
                    if let Some(error) = worker_pipeline
                        .bus()
                        .and_then(|bus| bus.pop_filtered(&[gst::MessageType::Error]))
                    {
                        let detail = match error.view() {
                            MessageView::Error(err) => err.error().to_string(),
                            _ => "Source stopped unexpectedly".into(),
                        };
                        set_update(
                            &worker_latest,
                            SourceUpdate {
                                frame: None,
                                pts_ns: None,
                                running_time_ns: None,
                                level: None,
                                status: format!("Error · {detail}"),
                            },
                        );
                        break;
                    }
                    set_update(
                        &worker_latest,
                        SourceUpdate {
                            frame: None,
                            pts_ns: None,
                            running_time_ns: None,
                            level: None,
                            status: "Waiting for frames (check source permissions and signal)"
                                .into(),
                        },
                    );
                    last_frame = std::time::Instant::now();
                }
            }
        })
        .map_err(|error| error.to_string())?;

    let picture = if is_audio {
        None
    } else {
        let picture = Picture::new();
        picture.set_can_shrink(true);
        picture.set_hexpand(true);
        picture.set_vexpand(true);
        Some(picture)
    };
    let meter = is_audio.then(|| {
        let meter = ProgressBar::new();
        meter.set_show_text(true);
        meter
    });
    let status = Label::new(Some("Starting…"));
    status.set_halign(gtk4::Align::Start);
    status.add_css_class("dim-label");
    let timeline = Label::new(Some("Waiting for first buffer"));
    timeline.set_halign(gtk4::Align::Start);
    timeline.add_css_class("monospace");

    let content = GtkBox::new(Orientation::Vertical, 8);
    if let Some(picture) = &picture {
        content.append(picture);
    }
    if let Some(meter) = &meter {
        content.append(meter);
    }
    content.append(&status);
    content.append(&timeline);
    let frame = Frame::new(Some(&label));
    frame.set_child(Some(&content));
    frame.set_hexpand(true);
    frame.set_vexpand(true);

    Ok(StartedTile {
        source_tile: SourceTile {
            frame,
            key,
            stop,
            pipeline,
            worker,
            latest,
            picture,
            status,
            timeline,
            meter,
        },
    })
}

fn discover_sources() -> Vec<SourceKind> {
    let mut sources = Vec::new();
    let monitor = gst::DeviceMonitor::new();
    let _ = monitor.add_filter(Some("Video/Source"), None);
    if monitor.start().is_ok() {
        for device in monitor.devices() {
            let Some(properties) = device.properties() else {
                continue;
            };
            if let Ok(path) = properties.get::<String>("device.path") {
                sources.push(SourceKind::Camera {
                    path,
                    name: device.display_name().to_string(),
                });
            }
        }
        monitor.stop();
    }
    sources.push(SourceKind::Screen);
    sources.push(SourceKind::JackAudio);

    if let Ok(output) = Command::new("adb").args(["devices", "-l"]).output()
        && output.status.success()
    {
        let listing = String::from_utf8_lossy(&output.stdout);
        for line in listing.lines().skip(1) {
            let mut columns = line.split_whitespace();
            let Some(serial) = columns.next() else {
                continue;
            };
            if columns.next() != Some("device") {
                continue;
            }
            let sdk = Command::new("adb")
                .args(["-s", serial, "shell", "getprop", "ro.build.version.sdk"])
                .output()
                .ok()
                .filter(|result| result.status.success())
                .map(|result| String::from_utf8_lossy(&result.stdout).trim().to_string())
                .unwrap_or_default();
            let camera_support = sdk
                .parse::<u32>()
                .map(|version| {
                    if version >= 31 {
                        "camera-capable"
                    } else {
                        "screen only (Android < 12)"
                    }
                })
                .unwrap_or("capability unknown");
            sources.push(SourceKind::Unavailable {
                name: format!(
                    "Android {serial} · scrcpy {camera_support} (preview adapter pending)"
                ),
            });
        }
    }
    sources
}

fn gst_quote(value: &str) -> String {
    value.replace('\\', "\\\\").replace('"', "\\\"")
}

fn rms_level(bytes: &[u8]) -> f64 {
    let mut sum = 0.0;
    let mut count = 0usize;
    for chunk in bytes.chunks_exact(4) {
        let value = f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]) as f64;
        sum += value * value;
        count += 1;
    }
    if count == 0 {
        0.0
    } else {
        (sum / count as f64).sqrt()
    }
}

fn set_update(latest: &Arc<Mutex<Option<SourceUpdate>>>, update: SourceUpdate) {
    if let Ok(mut slot) = latest.lock() {
        *slot = Some(update);
    }
}

fn rebuild_grid(grid: &gtk4::Grid, tiles: &[SourceTile]) {
    while let Some(child) = grid.first_child() {
        grid.remove(&child);
    }
    for (position, tile) in tiles.iter().enumerate() {
        let col = (position % 2) as i32;
        let row = (position / 2) as i32;
        let _ = tile;
        grid.attach(&tile.frame, col, row, 1, 1);
    }
}
