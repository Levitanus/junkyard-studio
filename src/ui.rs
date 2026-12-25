#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

use std::{
    cell::RefCell,
    path::PathBuf,
    rc::Rc,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

use gst::prelude::Cast as GstCast;
use gst::prelude::*;
use gstreamer as gst;
use gstreamer::MessageView;
use gtk4::{
    Application, ApplicationWindow, Box as GtkBox, Button, CheckButton, DropDown, Frame, Label,
    Orientation, Picture, ProgressBar, ScrolledWindow, SpinButton, StringList, gdk, glib,
    prelude::*,
};

use crate::{
    actions::{file_menu, recording as recording_actions},
    sources::{self, SourceKind},
};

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
    label: String,
    kind: SourceKind,
    stop: Arc<AtomicBool>,
    worker: JoinHandle<()>,
    runtime: sources::gstreamer::Runtime,
    latest: Arc<Mutex<Option<SourceUpdate>>>,
    picture: Option<Picture>,
    status: Label,
    timeline: Label,
    meter: Option<ProgressBar>,
    frame: Frame,
}

pub fn build_ui(app: &Application) {
    log::debug!("Building main application window");
    let window = ApplicationWindow::builder()
        .application(app)
        .title("Video Recorder")
        .default_width(1440)
        .default_height(900)
        .build();

    let root = GtkBox::new(Orientation::Vertical, 8);
    root.set_margin_top(8);
    root.set_margin_bottom(8);
    root.set_margin_start(8);
    root.set_margin_end(8);

    let overview = Label::new(Some("Waiting for sources…"));
    overview.set_halign(gtk4::Align::Start);
    overview.add_css_class("dim-label");

    file_menu::install(app, &overview);
    root.append(&gtk4::PopoverMenuBar::from_model(Some(&file_menu::menu())));

    let header = GtkBox::new(Orientation::Horizontal, 8);
    let title = Label::new(Some("Video Recorder"));
    title.add_css_class("title-2");
    title.set_halign(gtk4::Align::Start);
    let phase = Label::new(Some("SETUP · MONITOR ONLY"));
    phase.add_css_class("success");
    phase.set_halign(gtk4::Align::End);
    phase.set_hexpand(true);
    header.append(&title);
    header.append(&phase);
    root.append(&header);

    let available_sources = Rc::new(RefCell::new(sources::discover_sources()));
    log::info!(
        "Discovered {} available source(s)",
        available_sources.borrow().len()
    );
    let source_labels = available_sources
        .borrow()
        .iter()
        .map(SourceKind::label)
        .collect::<Vec<_>>();
    let source_string_refs = source_labels.iter().map(String::as_str).collect::<Vec<_>>();
    let source_model = StringList::new(&source_string_refs);
    let new_source_selector = DropDown::new(Some(source_model.clone()), None::<gtk4::Expression>);
    new_source_selector.set_hexpand(true);
    new_source_selector.connect_selected_notify({
        let sources = available_sources.clone();
        move |selector| {
            if let Some(source) = sources.borrow().get(selector.selected() as usize) {
                log::debug!("Selected available source '{}'", source.label());
            }
        }
    });
    let active_source_model = StringList::new(&[]);
    let active_source_selector =
        DropDown::new(Some(active_source_model.clone()), None::<gtk4::Expression>);
    active_source_selector.set_hexpand(true);
    let remove_button = Button::with_label("Remove");
    let source_enabled = CheckButton::with_label("Source enabled");
    source_enabled.set_active(false);
    source_enabled.set_tooltip_text(Some(
        "Enable or disable controls for the selected source; preview capture remains active.",
    ));
    let controls_scroll_content = GtkBox::new(Orientation::Vertical, 6);
    let name_mask_panel = GtkBox::new(Orientation::Vertical, 4);
    let control_panel = GtkBox::new(Orientation::Vertical, 6);
    control_panel.set_sensitive(false);
    let mask_label = Label::new(Some("Output name mask"));
    mask_label.set_halign(gtk4::Align::Start);
    let name_mask = gtk4::Entry::builder()
        .placeholder_text("$source_$datetime_$take")
        .hexpand(true)
        .build();
    name_mask.set_tooltip_text(Some(
        "$date, $time, $datetime, $take (take number), and $source are available. / separates folders.",
    ));
    name_mask_panel.append(&mask_label);
    name_mask_panel.append(&name_mask);
    name_mask_panel.append(&Label::new(Some(
        "$date = 2026-12-25  ·  $time = 23_45_03  ·  $datetime = 2026-12-25_23_45_03  ·  $take  ·  $source",
    )));
    controls_scroll_content.append(&name_mask_panel);
    controls_scroll_content.append(&control_panel);
    let source_controls_scroll = ScrolledWindow::builder()
        .child(&controls_scroll_content)
        .hexpand(true)
        .vexpand(true)
        .build();
    let controls_column = GtkBox::new(Orientation::Vertical, 6);
    controls_column.set_hexpand(true);
    controls_column.set_vexpand(true);
    controls_column.append(&source_controls_scroll);

    let active_source_column = GtkBox::new(Orientation::Vertical, 8);
    active_source_column.set_size_request(150, -1);
    let active_label = Label::new(Some("Active source"));
    active_label.set_halign(gtk4::Align::Start);
    active_source_column.append(&active_label);
    active_source_column.append(&active_source_selector);
    active_source_column.append(&remove_button);
    active_source_column.append(&source_enabled);

    let source_controls_row = GtkBox::new(Orientation::Horizontal, 10);
    source_controls_row.set_size_request(-1, 200);
    source_controls_row.append(&active_source_column);
    source_controls_row.append(&controls_column);
    let active_source_expander = gtk4::Expander::new(Some("Active source controls"));
    active_source_expander.set_expanded(true);
    active_source_expander.set_child(Some(&source_controls_row));
    root.append(&active_source_expander);

    let add_button = Button::with_label("Add source");
    let refresh_button = Button::with_label("Refresh");
    let output_path = gtk4::Entry::builder()
        .text(recording_actions::default_output_directory().to_string_lossy())
        .hexpand(true)
        .build();
    output_path.set_tooltip_text(Some("Folder where recordings are saved"));
    let browse_button = Button::with_label("Browse…");
    let record_button = Button::with_label("Start recording");
    let stop_button = Button::with_label("Stop recording");
    stop_button.set_sensitive(false);

    let output_row = GtkBox::new(Orientation::Horizontal, 8);
    output_row.append(&Label::new(Some("Output folder")));
    output_row.append(&output_path);
    output_row.append(&browse_button);
    let take_number = SpinButton::with_range(1.0, 1_000_000.0, 1.0);
    take_number.set_value(1.0);
    take_number.set_tooltip_text(Some("Increases after each recording is stopped"));
    let toolbar = GtkBox::new(Orientation::Horizontal, 8);
    toolbar.append(&new_source_selector);
    toolbar.append(&refresh_button);
    toolbar.append(&add_button);
    toolbar.append(&Label::new(Some("Take")));
    toolbar.append(&take_number);
    toolbar.append(&record_button);
    toolbar.append(&stop_button);

    let grid = gtk4::Grid::builder()
        .column_spacing(12)
        .row_spacing(12)
        .column_homogeneous(true)
        .row_homogeneous(true)
        .hexpand(true)
        .vexpand(true)
        .build();
    root.append(&overview);
    let scroll = ScrolledWindow::builder()
        .child(&grid)
        .hexpand(true)
        .vexpand(true)
        .build();
    root.append(&scroll);
    root.append(&output_row);
    root.append(&toolbar);

    let directory_dialog = gtk4::FileChooserNative::new(
        Some("Select output folder"),
        Some(&window),
        gtk4::FileChooserAction::SelectFolder,
        Some("Select"),
        Some("Cancel"),
    );
    browse_button.connect_clicked({
        let directory_dialog = directory_dialog.clone();
        move |_| {
            log::debug!("Opening output directory chooser");
            directory_dialog.show();
        }
    });
    directory_dialog.connect_response({
        let output_path = output_path.clone();
        move |dialog, response| {
            if response == gtk4::ResponseType::Accept
                && let Some(path) = dialog.file().and_then(|file| file.path())
            {
                log::info!("Selected output directory '{}'", path.display());
                output_path.set_text(&path.to_string_lossy());
            }
        }
    });

    window.set_child(Some(&root));

    let tiles: Rc<RefCell<Vec<SourceTile>>> = Rc::new(RefCell::new(Vec::new()));
    let control_panel = control_panel.clone();
    let recording: Rc<RefCell<Option<recording_actions::Session>>> = Rc::new(RefCell::new(None));
    let clock = gst::SystemClock::obtain().upcast::<gst::Clock>();
    let shared_base_time = clock.time();

    active_source_selector.connect_selected_notify({
        let tiles = tiles.clone();
        let control_panel = control_panel.clone();
        let source_enabled = source_enabled.clone();
        move |selector| {
            let selected = selector.selected() as usize;
            let source = tiles.borrow().get(selected).map(|tile| tile.kind.clone());
            if let Some(source) = source {
                log::debug!("Selected active source '{}'", source.label());
                sources::controls::build_source_controls(&control_panel, &source);
                source_enabled.set_active(true);
                control_panel.set_sensitive(true);
            }
        }
    });
    source_enabled.connect_toggled({
        let control_panel = control_panel.clone();
        move |button| {
            log::debug!(
                "{} controls for active source",
                if button.is_active() {
                    "Enabling"
                } else {
                    "Disabling"
                }
            );
            control_panel.set_sensitive(button.is_active())
        }
    });

    {
        let tiles = tiles.clone();
        let grid = grid.clone();
        let active_source_model = active_source_model.clone();
        let active_source_selector = active_source_selector.clone();
        let sources = available_sources.clone();
        let control_panel = control_panel.clone();
        let source_enabled = source_enabled.clone();
        let clock = clock.clone();
        let overview = overview.clone();
        let recording = recording.clone();
        add_button.connect_clicked(move |_| {
            if recording.borrow().is_some() {
                overview.set_text("Stop recording before changing sources.");
                return;
            }
            let index = new_source_selector.selected() as usize;
            let Some(source) = sources.borrow().get(index).cloned() else {
                log::warn!("Add source requested with invalid selection index {index}");
                return;
            };
            log::info!("Adding source '{}' ({})", source.label(), source.key());
            if tiles.borrow().iter().any(|tile| tile.key == source.key()) {
                log::warn!("Source '{}' is already active", source.label());
                overview.set_text("That source is already in the monitor.");
                return;
            }

            let source_label = source.label();
            match build_preview_tile(source, &clock, shared_base_time) {
                Ok(tile) => {
                    let position = tiles.borrow().len();
                    let col = (position % 2) as i32;
                    let row = (position / 2) as i32;
                    let added_label = tile.source_tile.label.clone();
                    grid.attach(&tile.source_tile.frame, col, row, 1, 1);
                    tiles.borrow_mut().push(tile.source_tile);
                    sync_active_source_list(&active_source_model, &tiles.borrow());
                    active_source_selector.set_selected(position as u32);
                    let source = tiles.borrow()[position].kind.clone();
                    sources::controls::build_source_controls(&control_panel, &source);
                    source_enabled.set_active(true);
                    control_panel.set_sensitive(true);
                    log::info!("Added source '{added_label}' at active-source index {position}");
                    grid.show();
                    overview.set_text(
                        "Sources share one GStreamer clock and base time; PTS is shown per stream.",
                    );
                }
                Err(error) => {
                    log::error!("Could not start source '{source_label}': {error}");
                    overview.set_text(&format!("Could not start source: {error}"));
                }
            }
        });
    }

    {
        let tiles = tiles.clone();
        let grid = grid.clone();
        let active_source_model = active_source_model.clone();
        let active_source_selector = active_source_selector.clone();
        let source_enabled = source_enabled.clone();
        let control_panel = control_panel.clone();
        let overview = overview.clone();
        let recording = recording.clone();
        remove_button.connect_clicked(move |_| {
            if recording.borrow().is_some() {
                overview.set_text("Stop recording before removing a source.");
                return;
            }
            let selected = active_source_selector.selected() as usize;
            let removed_tile = {
                let mut active_tiles = tiles.borrow_mut();
                (selected < active_tiles.len()).then(|| active_tiles.remove(selected))
            };
            let Some(removed_tile) = removed_tile else {
                log::warn!("Remove requested with no active source selected");
                overview.set_text("Select an active source to remove it.");
                return;
            };

            log::info!(
                "Removing active source '{}' at index {selected}",
                removed_tile.label
            );
            stop_source_tile(removed_tile);
            {
                let active_tiles = tiles.borrow();
                sync_active_source_list(&active_source_model, &active_tiles);
                if active_tiles.is_empty() {
                    source_enabled.set_active(false);
                    control_panel.set_sensitive(false);
                    while let Some(child) = control_panel.first_child() {
                        control_panel.remove(&child);
                    }
                } else {
                    active_source_selector
                        .set_selected(selected.min(active_tiles.len() - 1) as u32);
                }
                rebuild_grid(&grid, &active_tiles);
            }
            overview.set_text("Removed the selected source.");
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
        let recording = recording.clone();
        let tiles = tiles.clone();
        let output_path = output_path.clone();
        let record_button = record_button.clone();
        let stop_button = stop_button.clone();
        let overview = overview.clone();
        let phase = phase.clone();
        let record_button_action = record_button.clone();
        let stop_button_action = stop_button.clone();
        record_button.connect_clicked(move |_| {
            if recording.borrow().is_some() {
                return;
            }
            let tiles = tiles.borrow();
            if tiles.is_empty() {
                overview.set_text("Add a ready source first.");
                return;
            }
            let recording_sources = tiles
                .iter()
                .map(|tile| recording_actions::Source {
                    key: tile.key.clone(),
                    pipeline: tile.runtime.pipeline.clone(),
                    tee: tile.runtime.tee.clone(),
                    is_audio: tile.meter.is_some(),
                })
                .collect::<Vec<_>>();
            match recording_actions::start(
                &recording_sources,
                PathBuf::from(output_path.text().as_str()),
            ) {
                Ok(session) => {
                    log::info!(
                        "Recording started for {} source(s): {:?}",
                        session.files().len(),
                        session.files()
                    );
                    overview.set_text(&format!(
                        "Recording {} synchronized files",
                        session.files().len()
                    ));
                    phase.set_text("RECORDING");
                    *recording.borrow_mut() = Some(session);
                    record_button_action.set_sensitive(false);
                    stop_button_action.set_sensitive(true);
                }
                Err(error) => {
                    log::error!("Recording preflight failed: {error}");
                    overview.set_text(&format!("Recording preflight failed: {error}"));
                }
            }
        });
    }

    {
        let recording = recording.clone();
        let overview = overview.clone();
        let record_button = record_button.clone();
        let stop_button = stop_button.clone();
        let phase = phase.clone();
        let take_number = take_number.clone();
        let record_button_action = record_button.clone();
        let stop_button_action = stop_button.clone();
        stop_button.connect_clicked(move |_| {
            if let Some(session) = recording.borrow_mut().take() {
                match recording_actions::finish(session) {
                    Ok(files) => {
                        log::info!("Recording finalized: {files:?}");
                        overview.set_text(&format!("Saved {} source files", files.len()));
                    }
                    Err(error) => {
                        log::error!("Recording finalization failed: {error}");
                        overview.set_text(&format!("Finalization issue: {error}"));
                    }
                }
                take_number.set_value(take_number.value() + 1.0);
                phase.set_text("SETUP · MONITOR ONLY");
                record_button_action.set_sensitive(true);
                stop_button_action.set_sensitive(false);
            }
        });
    }

    {
        let sources = available_sources.clone();
        let source_model = source_model.clone();
        let overview = overview.clone();
        let recording = recording.clone();
        refresh_button.connect_clicked(move |_| {
            if recording.borrow().is_some() {
                overview.set_text("Stop recording before refreshing sources.");
                return;
            }
            let updated = sources::discover_sources();
            log::info!(
                "Refreshed available source list: {} source(s)",
                updated.len()
            );
            source_model.splice(0, source_model.n_items(), &[]);
            for source in &updated {
                source_model.append(&source.label());
            }
            *sources.borrow_mut() = updated;
            overview.set_text("Source list refreshed. Existing previews keep running.");
        });
    }

    window.connect_close_request({
        let recording = recording.clone();
        let tiles = tiles.clone();
        move |_| {
            log::info!("Application window close requested");
            if let Some(session) = recording.borrow_mut().take() {
                if let Err(error) = recording_actions::finish(session) {
                    log::error!("Could not finalize recording during shutdown: {error}");
                }
            }
            for tile in tiles.borrow_mut().drain(..) {
                stop_source_tile(tile);
            }
            glib::Propagation::Proceed
        }
    });

    window.present();
    log::info!("Main application window presented");
}

struct StartedTile {
    source_tile: SourceTile,
}

fn build_preview_tile(
    source: SourceKind,
    clock: &gst::Clock,
    shared_base_time: gst::ClockTime,
) -> Result<StartedTile, String> {
    let label = source.label();
    let key = source.key();
    let kind = source.clone();
    let capture = sources::gstreamer::start_capture(&source, clock, shared_base_time)?;
    let is_audio = capture.is_audio;
    let sink = capture.sink;
    let runtime = capture.runtime;
    let pipeline = runtime.pipeline.clone();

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
            let mut logged_first_sample = false;
            while !worker_stop.load(Ordering::Relaxed) {
                if let Some(sample) = sink.try_pull_sample(gst::ClockTime::from_mseconds(100)) {
                    last_frame = std::time::Instant::now();
                    if !logged_first_sample {
                        log::info!("First sample received from '{worker_label}'");
                        logged_first_sample = true;
                    }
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
                            .map(|map| sources::jack::rms_level(map.as_slice()))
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
                            MessageView::Error(err) => {
                                log::error!(
                                    "GStreamer error from '{}': {} ({:?})",
                                    worker_label,
                                    err.error(),
                                    err.debug()
                                );
                                err.error().to_string()
                            }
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
                    log::warn!(
                        "No sample from '{}' for five seconds; waiting for source data",
                        worker_label
                    );
                    last_frame = std::time::Instant::now();
                }
            }
            log::debug!("Preview worker for '{worker_label}' stopped");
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
            label,
            kind,
            stop,
            runtime,
            worker,
            latest,
            picture,
            status,
            timeline,
            meter,
        },
    })
}

fn set_update(latest: &Arc<Mutex<Option<SourceUpdate>>>, update: SourceUpdate) {
    if let Ok(mut slot) = latest.lock() {
        *slot = Some(update);
    }
}

fn sync_active_source_list(model: &StringList, tiles: &[SourceTile]) {
    model.splice(0, model.n_items(), &[]);
    for tile in tiles {
        model.append(&tile.label);
    }
}

fn stop_source_tile(tile: SourceTile) {
    log::info!("Stopping active source '{}'", tile.label);
    tile.stop.store(true, Ordering::Relaxed);
    if tile.worker.join().is_err() {
        log::error!("Preview worker for '{}' panicked", tile.label);
    }
    tile.runtime.stop(&tile.label);
    log::info!("Stopped active source '{}'", tile.label);
}

fn rebuild_grid(grid: &gtk4::Grid, tiles: &[SourceTile]) {
    while let Some(child) = grid.first_child() {
        grid.remove(&child);
    }
    for (position, tile) in tiles.iter().enumerate() {
        let col = (position % 2) as i32;
        let row = (position / 2) as i32;
        grid.attach(&tile.frame, col, row, 1, 1);
    }
}
