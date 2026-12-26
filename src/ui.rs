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
use gstreamer_app as gst_app;
use gtk4::{
    Application, ApplicationWindow, Box as GtkBox, Button, CheckButton, DropDown, Frame, Label,
    Orientation, Picture, ProgressBar, ScrolledWindow, SpinButton, StringList, gdk, glib,
    prelude::*,
};

use crate::{
    actions::{file_menu, recording as recording_actions},
    session::{SavedSource, SessionFile},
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
    kind: Option<SourceKind>,
    saved: SavedSource,
    effective_offset_ms: i64,
    enabled: bool,
    active_mode: Option<sources::v4l2::CameraMode>,
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
    runtime: Option<sources::gstreamer::Runtime>,
    phonecam_controls: sources::phonecam::CameraControls,
    latest: Arc<Mutex<Option<SourceUpdate>>>,
    clock: gst::Clock,
    shared_base_time: gst::ClockTime,
    picture: Option<Picture>,
    status: Label,
    timeline: Label,
    meter: Option<ProgressBar>,
    health_indicator: Label,
    frame: Frame,
}

fn install_theme() {
    let provider = gtk4::CssProvider::new();
    provider.load_from_data(
        "\
        @define-color window_bg_color #17191B;\
        @define-color view_bg_color #202326;\
        @define-color headerbar_bg_color #202326;\
        @define-color card_bg_color #292D30;\
        @define-color popover_bg_color #292D30;\
        @define-color sidebar_bg_color #202326;\
        @define-color theme_fg_color #E5E8E4;\
        @define-color theme_text_color #E5E8E4;\
        @define-color secondary_text_color #AAB2B0;\
        @define-color accent_color #B6D957;\
        @define-color accent_bg_color #B6D957;\
        @define-color accent_fg_color #17191B;\
        @define-color borders #353A3D;\
        @define-color theme_bg_color #202326;\
        @define-color theme_base_color #202326;\
        @define-color theme_selected_bg_color #B6D957;\
        @define-color theme_selected_fg_color #17191B;\
        @define-color insensitive_bg_color #202326;\
        @define-color insensitive_fg_color #AAB2B0;\
        window, .background {\
            background-color: @window_bg_color;\
            color: @theme_fg_color;\
        }\
        frame {\
            border-color: @borders;\
        }\
        button, menubutton, dropdown, combobox, entry, spinbutton, textview,\
        .dropdown, .card {\
            background-color: @card_bg_color;\
            background-image: none;\
            box-shadow: none;\
            border-color: @borders;\
            outline-color: @borders;\
            color: @theme_fg_color;\
        }\
        button > *, menubutton > button, dropdown > button, combobox > button {\
            background-color: transparent;\
            background-image: none;\
            box-shadow: none;\
            color: @theme_fg_color;\
        }\
        popover, popover > contents, popover contents, menu, .menu,\
        .popover, modelbutton, listview, row {\
            background-color: @card_bg_color;\
            background-image: none;\
            color: @theme_fg_color;\
        }\
        label.dim-label {\
            color: @secondary_text_color;\
        }\
        menubar, menubar > item, .view, listview, .menu {\
            background-color: @view_bg_color;\
            background-image: none;\
            color: @theme_fg_color;\
        }\
        button:hover, menubutton:hover, dropdown:hover, modelbutton:hover,\
        menuitem:hover {\
            background-color: #343A3D;\
            background-image: none;\
            color: @theme_fg_color;\
        }\
        button:checked, button:active, dropdown:active, modelbutton:active,\
        row:selected, selection {\
            background-color: @accent_bg_color;\
            background-image: none;\
            color: @accent_fg_color;\
        }\
        button:disabled, entry:disabled, dropdown:disabled, spinbutton:disabled {\
            background-color: @view_bg_color;\
            color: @secondary_text_color;\
        }\
        button.record-button {\
            background-color: @accent_bg_color;\
            color: #17191B;\
            font-weight: bold;\
        }\
        button.record-button label {\
            color: #17191B;\
        }\
        button.record-button:hover {\
            background-color: #C7E66B;\
            color: #17191B;\
        }\
        button.record-button:hover label {\
            color: #17191B;\
        }\
        button, entry, dropdown, combobox, spinbutton {\
            border-color: @borders;\
            outline-color: @borders;\
            box-shadow: none;\
        }\
        checkbutton check {\
            background-color: @view_bg_color;\
            background-image: none;\
            border-color: @borders;\
            color: @theme_fg_color;\
        }\
        checkbutton:checked check, checkbutton check:checked {\
            background-color: @accent_color;\
            background-image: none;\
            border-color: @accent_color;\
            color: @accent_fg_color;\
        }\
        checkbutton:checked check label {\
            color: @accent_fg_color;\
        }\
        scale trough, scale.horizontal trough, scale.vertical trough,\
        scale trough fill, scale.horizontal trough fill, scale.vertical trough fill {\
            background: @card_bg_color;\
            background-color: @card_bg_color;\
            background-image: none;\
            border-color: @borders;\
        }\
        scale highlight, scale trough highlight,\
        scale.horizontal trough highlight, scale.vertical trough highlight {\
            background-color: @accent_color;\
            background-image: none;\
            border-color: @accent_color;\
        }\
        scale slider {\
            background-color: @accent_color;\
            background-image: none;\
            border-color: @borders;\
            box-shadow: none;\
        }\
        scale:disabled trough, scale:disabled trough > highlight,\
        scale:disabled trough > fill, scale:disabled slider {\
            background-color: @card_bg_color;\
            background-image: none;\
            border-color: @borders;\
            color: @secondary_text_color;\
            box-shadow: none;\
        }\
        progressbar progress {\
            background-color: @accent_bg_color;\
        }\
        .health-indicator.success {\
            color: @accent_color;\
        }\
        .health-indicator.error {\
            color: #fb7185;\
        }\
        ",
    );
    if let Some(display) = gdk::Display::default() {
        gtk4::style_context_add_provider_for_display(
            &display,
            &provider,
            gtk4::STYLE_PROVIDER_PRIORITY_APPLICATION,
        );
    }
}

pub fn build_ui(app: &Application) {
    install_theme();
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
    let live_status = Label::new(Some("Waiting for source status…"));
    live_status.set_halign(gtk4::Align::Start);
    live_status.add_css_class("dim-label");

    root.append(&gtk4::PopoverMenuBar::from_model(Some(&file_menu::menu())));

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
    active_source_selector.set_size_request(134, -1);
    let monitor_model = StringList::new(&["Grid", "Selected source", "Health only"]);
    let monitor_selector = DropDown::new(Some(monitor_model), None::<gtk4::Expression>);
    monitor_selector.set_selected(0);
    let remove_button = Button::with_label("Remove");
    let source_enabled = CheckButton::with_label("Source enabled");
    source_enabled.set_active(false);
    source_enabled.set_tooltip_text(Some(
        "Start or stop the selected source preview. Unavailable sources can be retried here.",
    ));
    let controls_scroll_content = GtkBox::new(Orientation::Vertical, 6);
    controls_scroll_content.set_size_request(300, -1);
    controls_scroll_content.set_hexpand(true);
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
        .vexpand(false)
        .hscrollbar_policy(gtk4::PolicyType::Automatic)
        .vscrollbar_policy(gtk4::PolicyType::Automatic)
        .min_content_height(200)
        .build();
    let controls_height_cap = gdk::Display::default()
        .map(|display| display.monitors())
        .and_then(|monitors| monitors.item(0))
        .and_then(|monitor| glib::object::Cast::downcast::<gdk::Monitor>(monitor).ok())
        .map(|monitor| (monitor.geometry().height() / 5).max(200))
        .unwrap_or(200);
    source_controls_scroll.set_max_content_height(controls_height_cap);
    let controls_column = GtkBox::new(Orientation::Vertical, 6);
    controls_column.set_hexpand(true);
    controls_column.set_vexpand(false);
    controls_column.append(&source_controls_scroll);

    let active_source_column = GtkBox::new(Orientation::Vertical, 8);
    active_source_column.set_size_request(150, -1);
    active_source_column.set_hexpand(false);
    active_source_column.set_vexpand(false);
    active_source_column.set_halign(gtk4::Align::Start);
    let active_label = Label::new(Some("Active source"));
    active_label.set_halign(gtk4::Align::Start);
    active_source_column.append(&active_label);
    active_source_column.append(&active_source_selector);
    let monitor_label = Label::new(Some("Monitor mode"));
    monitor_label.set_halign(gtk4::Align::Start);
    active_source_column.append(&monitor_label);
    active_source_column.append(&monitor_selector);
    active_source_column.append(&remove_button);
    active_source_column.append(&source_enabled);

    let source_controls_row = GtkBox::new(Orientation::Horizontal, 10);
    source_controls_row.set_hexpand(true);
    source_controls_row.set_vexpand(false);
    source_controls_row.append(&active_source_column);
    source_controls_row.append(&controls_column);
    controls_column.set_hexpand(true);
    controls_column.set_halign(gtk4::Align::Fill);
    source_controls_row.set_halign(gtk4::Align::Fill);
    let active_source_expander = gtk4::Expander::new(Some("Active source controls"));
    active_source_expander.set_expanded(true);
    active_source_expander.set_hexpand(true);
    active_source_expander.set_vexpand(false);
    active_source_expander.set_child(Some(&source_controls_row));
    root.append(&active_source_expander);

    let add_button = Button::with_label("Add source");
    let refresh_button = Button::with_label("Refresh");
    let initial_output_directory = crate::preferences::last_directory("recording")
        .unwrap_or_else(recording_actions::default_output_directory);
    let output_path = gtk4::Entry::builder()
        .text(initial_output_directory.to_string_lossy())
        .hexpand(true)
        .build();
    output_path.set_tooltip_text(Some("Folder where recordings are saved"));
    let browse_button = Button::with_label("Browse…");
    let record_button = Button::with_label("Start production recording");
    record_button.add_css_class("record-button");
    let grid_record_button = Button::with_label("Start grid test");
    grid_record_button.set_tooltip_text(Some(
        "Record the visible source mosaic and the JACK audio reference into one Matroska file.",
    ));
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
    toolbar.append(&grid_record_button);

    let grid = gtk4::Grid::builder()
        .column_spacing(12)
        .row_spacing(12)
        .column_homogeneous(true)
        .row_homogeneous(false)
        .hexpand(true)
        .vexpand(true)
        .build();
    grid.set_hexpand(true);
    grid.set_vexpand(true);
    root.append(&overview);
    root.append(&live_status);
    let scroll = ScrolledWindow::builder()
        .child(&grid)
        .hexpand(true)
        .vexpand(true)
        .hscrollbar_policy(gtk4::PolicyType::Never)
        .vscrollbar_policy(gtk4::PolicyType::Automatic)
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
            if let Some(folder) = crate::preferences::last_directory("recording") {
                let folder = gtk4::gio::File::for_path(folder);
                let _ = directory_dialog.set_current_folder(Some(&folder));
            }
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
                crate::preferences::remember_directory("recording", path.clone());
                log::info!("Selected output directory '{}'", path.display());
                output_path.set_text(&path.to_string_lossy());
            }
        }
    });

    window.set_child(Some(&root));

    let tiles: Rc<RefCell<Vec<SourceTile>>> = Rc::new(RefCell::new(Vec::new()));
    let control_panel = control_panel.clone();
    let recording: Rc<RefCell<Option<recording_actions::Session>>> = Rc::new(RefCell::new(None));
    let grid_recording: Rc<RefCell<Option<crate::actions::grid_recording::Session>>> =
        Rc::new(RefCell::new(None));
    let clock = gst::SystemClock::obtain().upcast::<gst::Clock>();
    let shared_base_time = clock.time();
    active_source_selector.connect_selected_notify({
        let tiles = tiles.clone();
        let control_panel = control_panel.clone();
        let source_enabled = source_enabled.clone();
        let recording = recording.clone();
        let grid_recording = grid_recording.clone();
        let grid = grid.clone();
        let monitor_selector = monitor_selector.clone();
        move |selector| {
            let selected = selector.selected() as usize;
            let selected_source = {
                tiles
                    .borrow()
                    .get(selected)
                    .map(|tile| (tile.kind.clone(), tile.enabled))
            };
            if let Some((source, enabled)) = selected_source {
                if let Some(source) = source {
                    log::debug!("Selected active source '{}'", source.label());
                }
                build_active_source_controls(&control_panel, &tiles, selected, &recording);
                update_monitor_layout(
                    &grid,
                    &tiles.borrow(),
                    monitor_selector.selected(),
                    selected,
                );
                source_enabled.set_active(enabled);
                control_panel.set_sensitive(
                    recording.borrow().is_none() && grid_recording.borrow().is_none(),
                );
            }
        }
    });
    monitor_selector.connect_selected_notify({
        let grid = grid.clone();
        let tiles = tiles.clone();
        let active_source_selector = active_source_selector.clone();
        move |selector| {
            update_monitor_layout(
                &grid,
                &tiles.borrow(),
                selector.selected(),
                active_source_selector.selected() as usize,
            );
        }
    });
    source_enabled.connect_toggled({
        let window = window.clone();
        let tiles = tiles.clone();
        let grid = grid.clone();
        let active_source_selector = active_source_selector.clone();
        let monitor_selector = monitor_selector.clone();
        let control_panel = control_panel.clone();
        let recording = recording.clone();
        let grid_recording = grid_recording.clone();
        let sources = available_sources.clone();
        let source_model = source_model.clone();
        let overview = overview.clone();
        let capture_clock = clock.clone();
        move |button| {
            let selected = active_source_selector.selected() as usize;
            let desired_enabled = button.is_active();
            let state = {
                tiles
                    .borrow()
                    .get(selected)
                    .map(|tile| (tile.enabled, tile.saved.clone()))
            };
            let Some((currently_enabled, mut saved)) = state else {
                control_panel.set_sensitive(false);
                return;
            };
            if desired_enabled == currently_enabled {
                control_panel.set_sensitive(
                    desired_enabled
                        && recording.borrow().is_none()
                        && grid_recording.borrow().is_none(),
                );
                return;
            }
            if recording.borrow().is_some() || grid_recording.borrow().is_some() {
                button.set_active(currently_enabled);
                return;
            }

            if !desired_enabled {
                let mut active_tiles = tiles.borrow_mut();
                let Some(tile) = active_tiles.get_mut(selected) else {
                    return;
                };
                // Capture live settings before stopping the source. For V4L2, the
                // controls are applied directly to the device and may not yet be
                // reflected in tile.saved; snapshot_source reads the current values.
                saved = snapshot_source(tile);
                saved.enabled = false;
                let (kind, active_mode, label, clock, base_time) = (
                    tile.kind.clone(),
                    tile.active_mode.clone(),
                    tile.label.clone(),
                    tile.clock.clone(),
                    tile.shared_base_time,
                );
                stop_tile_capture(tile);
                tile.saved = saved.clone();
                let replacement = create_source_tile(
                    kind,
                    saved,
                    active_mode,
                    None,
                    "Source disabled".into(),
                    &clock,
                    base_time,
                );
                match replacement {
                    Ok(replacement) => {
                        let old_frame = tile.frame.clone();
                        grid.remove(&old_frame);
                        *tile = replacement;
                        attach_tile_frame(&grid, selected, &tile.frame);
                    }
                    Err(error) => {
                        log::error!("Could not update disabled source tile: {error}");
                    }
                }
                drop(active_tiles);
                apply_normalized_offsets(&mut tiles.borrow_mut());
                build_active_source_controls(&control_panel, &tiles, selected, &recording);
                control_panel.set_sensitive(
                    recording.borrow().is_none() && grid_recording.borrow().is_none(),
                );
                overview.set_text(&format!("Stopped source '{label}'."));
                return;
            }

            let discovered = sources::discover_sources();
            update_available_source_list(&source_model, &sources, discovered.clone());
            let Some(mut source) = discovered
                .iter()
                .find(|source| saved.matches(source))
                .cloned()
            else {
                let message = format!(
                    "Source '{}' ({}) is not currently available.",
                    saved.label, saved.identifier
                );
                overview.set_text(&message);
                file_menu::show_error(&window, &message);
                button.set_active(false);
                build_active_source_controls(&control_panel, &tiles, selected, &recording);
                control_panel.set_sensitive(
                    recording.borrow().is_none() && grid_recording.borrow().is_none(),
                );
                return;
            };
            apply_saved_controls(&source, &saved);
            refresh_source_controls(&mut source);
            let mode = selected_camera_mode(&source, &saved);
            let capture = start_source_capture(
                &source,
                mode.as_ref(),
                &capture_clock,
                shared_base_time,
                saved.offset_ms,
            );
            let capture = match capture {
                Ok(capture) => capture,
                Err(error) => {
                    log::error!("Could not enable source '{}': {error}", saved.label);
                    saved.enabled = false;
                    let replacement = create_source_tile(
                        Some(source),
                        saved.clone(),
                        mode,
                        None,
                        format!("Disabled · {error}"),
                        &capture_clock,
                        shared_base_time,
                    );
                    if let Ok(replacement) = replacement
                        && let Some(tile) = tiles.borrow_mut().get_mut(selected)
                    {
                        let old_frame = tile.frame.clone();
                        grid.remove(&old_frame);
                        *tile = replacement;
                        attach_tile_frame(&grid, selected, &tile.frame);
                    }
                    file_menu::show_error(&window, &error);
                    button.set_active(false);
                    control_panel.set_sensitive(false);
                    build_active_source_controls(&control_panel, &tiles, selected, &recording);
                    return;
                }
            };
            saved.enabled = true;
            let replacement = create_source_tile(
                Some(source),
                saved.clone(),
                mode,
                Some(capture),
                "Source enabled".into(),
                &capture_clock,
                shared_base_time,
            );
            match replacement {
                Ok(replacement) => {
                    if let Some(tile) = tiles.borrow_mut().get_mut(selected) {
                        let old_frame = tile.frame.clone();
                        grid.remove(&old_frame);
                        *tile = replacement;
                        attach_tile_frame(&grid, selected, &tile.frame);
                    }
                }
                Err(error) => {
                    file_menu::show_error(&window, &error);
                    button.set_active(false);
                    return;
                }
            }
            apply_saved_phone_controls(&tiles, selected);
            apply_normalized_offsets(&mut tiles.borrow_mut());
            update_monitor_layout(
                &grid,
                &tiles.borrow(),
                monitor_selector.selected(),
                active_source_selector.selected() as usize,
            );
            build_active_source_controls(&control_panel, &tiles, selected, &recording);
            control_panel
                .set_sensitive(recording.borrow().is_none() && grid_recording.borrow().is_none());
            overview.set_text(&format!("Enabled source '{}'.", saved.label));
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
        let grid_recording = grid_recording.clone();
        add_button.connect_clicked(move |_| {
            if recording.borrow().is_some() || grid_recording.borrow().is_some() {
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
            let Some(saved) = SavedSource::from_source(&source) else {
                overview.set_text("This source type cannot be saved in a session.");
                return;
            };
            let mode = selected_camera_mode(&source, &saved);
            match start_source_capture(
                &source,
                mode.as_ref(),
                &clock,
                shared_base_time,
                saved.offset_ms,
            )
            .and_then(|capture| {
                create_source_tile(
                    Some(source.clone()),
                    saved.clone(),
                    mode,
                    Some(capture),
                    "Starting…".into(),
                    &clock,
                    shared_base_time,
                )
            }) {
                Ok(tile) => {
                    let position = tiles.borrow().len();
                    let col = (position % 2) as i32;
                    let row = (position / 2) as i32;
                    let added_label = tile.label.clone();
                    grid.attach(&tile.frame, col, row, 1, 1);
                    tiles.borrow_mut().push(tile);
                    apply_normalized_offsets(&mut tiles.borrow_mut());
                    let labels = active_source_labels(&tiles);
                    sync_active_source_list(&active_source_model, &labels);
                    active_source_selector.set_selected(position as u32);
                    build_active_source_controls(&control_panel, &tiles, position, &recording);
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
        let monitor_selector = monitor_selector.clone();
        let overview = overview.clone();
        let recording = recording.clone();
        let grid_recording = grid_recording.clone();
        remove_button.connect_clicked(move |_| {
            if recording.borrow().is_some() || grid_recording.borrow().is_some() {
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
            let (labels, remaining, next_selection) = {
                let active_tiles = tiles.borrow();
                (
                    active_tiles
                        .iter()
                        .map(|tile| tile.label.clone())
                        .collect::<Vec<_>>(),
                    active_tiles.is_empty(),
                    active_tiles.len().checked_sub(1),
                )
            };
            sync_active_source_list(&active_source_model, &labels);
            if remaining {
                source_enabled.set_active(false);
                control_panel.set_sensitive(false);
                while let Some(child) = control_panel.first_child() {
                    control_panel.remove(&child);
                }
            } else if let Some(last_index) = next_selection {
                active_source_selector.set_selected(selected.min(last_index) as u32);
                build_active_source_controls(
                    &control_panel,
                    &tiles,
                    active_source_selector.selected() as usize,
                    &recording,
                );
                source_enabled
                    .set_active(tiles.borrow()[active_source_selector.selected() as usize].enabled);
                control_panel.set_sensitive(true);
            }
            update_monitor_layout(
                &grid,
                &tiles.borrow(),
                monitor_selector.selected(),
                active_source_selector.selected() as usize,
            );
            apply_normalized_offsets(&mut tiles.borrow_mut());
            overview.set_text("Removed the selected source.");
        });
    }

    {
        let tiles = tiles.clone();
        let live_status = live_status.clone();
        let window = window.clone();
        let source_enabled = source_enabled.clone();
        let active_source_selector = active_source_selector.clone();
        let control_panel = control_panel.clone();
        let start = std::time::Instant::now();
        let recording = recording.clone();
        let grid_recording = grid_recording.clone();
        let recording_overview = overview.clone();
        let record_button = record_button.clone();
        glib::timeout_add_local(Duration::from_millis(33), move || {
            let mut statuses = Vec::new();
            let mut failed_sources = Vec::new();
            if let Some(session) = recording.borrow_mut().as_mut() {
                for (key, error) in session.check_health() {
                    failed_sources.push((key, format!("Error · {error}")));
                }
            }
            for tile in tiles.borrow_mut().iter_mut() {
                if tile.enabled
                    && let Some(runtime) = tile.runtime.as_mut()
                    && let Err(error) = runtime.check_health()
                {
                    log::error!("Active source '{}' failed: {error}", tile.label);
                    set_update(
                        &tile.latest,
                        SourceUpdate {
                            frame: None,
                            pts_ns: None,
                            running_time_ns: None,
                            level: None,
                            status: format!("Error · {error}"),
                        },
                    );
                }
                if let Ok(mut latest) = tile.latest.lock()
                    && let Some(update) = latest.take()
                {
                    tile.status.set_text(&update.status);
                    let healthy = tile.enabled
                        && update.status.starts_with("Live · ")
                        && !update.status.starts_with("Error · ");
                    tile.health_indicator.set_text(&format!(
                        "●  {} · {}",
                        tile.label,
                        if healthy { "healthy" } else { "unhealthy" }
                    ));
                    tile.health_indicator.remove_css_class("success");
                    tile.health_indicator.remove_css_class("error");
                    tile.health_indicator
                        .add_css_class(if healthy { "success" } else { "error" });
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
                        .map(|ns| {
                            let offset_ns = tile.effective_offset_ms.saturating_mul(1_000_000);
                            let aligned_ns = (i128::from(ns) + i128::from(offset_ns)).max(0);
                            format!("aligned {:.3}s", aligned_ns as f64 / 1_000_000_000.0)
                        })
                        .unwrap_or_else(|| "session time unavailable".into());
                    tile.timeline.set_text(&format!(
                        "offset {:+}ms · {running_time} · source {pts}",
                        tile.effective_offset_ms
                    ));
                    if let (Some(meter), Some(level)) = (&tile.meter, update.level) {
                        meter.set_fraction(level.clamp(0.0, 1.0));
                        meter.set_text(Some(&format!("Input level · {:.0}%", level * 100.0)));
                    }
                }
                if tile.enabled && tile.status.text().starts_with("Error · ") {
                    failed_sources.push((tile.key.clone(), tile.status.text().to_string()));
                }
                statuses.push(tile.status.text().to_string());
            }
            if !failed_sources.is_empty() {
                failed_sources.sort_by(|left, right| left.0.cmp(&right.0));
                failed_sources.dedup_by(|left, right| {
                    if left.0 == right.0 {
                        if left.1 != right.1 {
                            left.1 = format!("{}; {}", left.1, right.1);
                        }
                        true
                    } else {
                        false
                    }
                });
                let mut finalized_sources = Vec::new();
                if let Some(session) = recording.borrow_mut().as_mut() {
                    for (key, error) in &failed_sources {
                        let failure = error.strip_prefix("Error · ").unwrap_or(error).to_string();
                        match session.finish_source(key, Some(failure)) {
                            Ok(()) => finalized_sources.push(key.clone()),
                            Err(finalize_error) => log::error!(
                                "Could not finalize recording for failed source '{key}': {finalize_error}"
                            ),
                        }
                    }
                }
                for (key, error) in &failed_sources {
                    if let Some(tile) = tiles.borrow_mut().iter_mut().find(|tile| tile.key == *key)
                    {
                        tile.saved.enabled = false;
                        set_update(
                            &tile.latest,
                            SourceUpdate {
                                frame: None,
                                pts_ns: None,
                                running_time_ns: None,
                                level: None,
                                status: error.clone(),
                            },
                        );
                        stop_tile_capture(tile);
                    }
                }
                let no_active_sources = recording
                    .borrow()
                    .as_ref()
                    .is_some_and(|session| !session.has_active_sources());
                if no_active_sources {
                    if let Some(mut session) = recording.borrow_mut().take()
                        && let Err(error) = recording_actions::finish(&mut session)
                    {
                        log::error!("Could not finalize completed recording session: {error}");
                    }
                    record_button.set_label("Start production recording");
                    source_enabled.set_sensitive(true);
                    control_panel.set_sensitive(source_enabled.is_active());
                    recording_overview.set_text("All sources stopped; recording files finalized.");
                } else if !finalized_sources.is_empty() {
                    recording_overview.set_text(&format!(
                        "Finalized {} failed source file(s); remaining sources continue recording.",
                        finalized_sources.len()
                    ));
                }
                if grid_recording.borrow().is_some() {
                    log::error!(
                        "Grid recording input failed; use Stop grid test to finalize the recording"
                    );
                }
                let selected = active_source_selector.selected() as usize;
                let selected_key = tiles.borrow().get(selected).map(|tile| tile.key.clone());
                if selected_key.is_some_and(|key| {
                    failed_sources
                        .iter()
                        .any(|(failed_key, _)| failed_key == &key)
                }) {
                    source_enabled.set_active(false);
                    control_panel.set_sensitive(false);
                }
                let message = failed_sources
                    .iter()
                    .map(|(_, status)| status.as_str())
                    .collect::<Vec<_>>()
                    .join("\n");
                file_menu::show_error(&window, &message);
            }
            let elapsed = start.elapsed().as_secs_f64();
            if statuses.is_empty() {
                live_status.set_text(
                    "No sources in monitor. Select a camera, X11 screen, or JACK input above.",
                );
            } else {
                live_status.set_text(&format!(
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
        let take_number = take_number.clone();
        let control_panel = control_panel.clone();
        let source_enabled = source_enabled.clone();
        let overview = overview.clone();
        let grid_recording = grid_recording.clone();
        let record_button_action = record_button.clone();
        record_button.connect_clicked(move |_| {
            if recording.borrow().is_some() {
                let result = recording
                    .borrow_mut()
                    .as_mut()
                    .map(recording_actions::finish);
                match result {
                    Some(Ok(files)) => {
                        log::info!("Recording finalized: {files:?}");
                        overview.set_text(&format!("Saved {} source files", files.len()));
                        recording.borrow_mut().take();
                        record_button_action.set_label("Start production recording");
                        take_number.set_value(take_number.value() + 1.0);
                        source_enabled.set_sensitive(true);
                        control_panel.set_sensitive(source_enabled.is_active());
                    }
                    Some(Err(error)) => {
                        log::error!("Recording finalization failed: {error}");
                        overview.set_text(&format!(
                            "Could not finalize yet; click Stop to retry: {error}"
                        ));
                    }
                    None => {}
                }
                return;
            }
            if grid_recording.borrow().is_some() {
                overview.set_text("Stop the grid test before starting production recording.");
                return;
            }
            let tiles = tiles.borrow();
            if !tiles.iter().any(|tile| tile.enabled) {
                overview.set_text("Add a ready source first.");
                return;
            }
            let recording_sources = tiles
                .iter()
                .filter(|tile| tile.enabled)
                .map(|tile| {
                    let runtime = tile.runtime.as_ref().ok_or_else(|| {
                        format!(
                            "Source '{}' is unavailable after a camera-mode failure",
                            tile.label
                        )
                    })?;
                    Ok(recording_actions::Source {
                        key: tile.key.clone(),
                        pipeline: runtime.pipeline.clone(),
                        tee: runtime
                            .recording_tee
                            .clone()
                            .unwrap_or_else(|| runtime.tee.clone()),
                        is_audio: tile.meter.is_some(),
                        timeline_offset_ms: tile.effective_offset_ms,
                        timecode_fps: tile
                            .active_mode
                            .as_ref()
                            .and_then(|mode| {
                                i32::try_from(mode.fps)
                                    .ok()
                                    .map(|fps| gst::Fraction::new(fps, 1))
                            })
                            .or_else(|| {
                                runtime
                                    .recording_video_format
                                    .map(|_| gst::Fraction::new(30, 1))
                            }),
                        recording_video_format: runtime.recording_video_format,
                        native_scrcpy: runtime.scrcpy_config.clone(),
                    })
                })
                .collect::<Result<Vec<_>, String>>();
            let recording_sources = match recording_sources {
                Ok(sources) => sources,
                Err(error) => {
                    overview.set_text(&error);
                    return;
                }
            };
            match recording_actions::start(
                &recording_sources,
                PathBuf::from(output_path.text().as_str()),
            ) {
                Ok(session) => {
                    crate::preferences::remember_directory(
                        "recording",
                        PathBuf::from(output_path.text().as_str()),
                    );
                    log::info!(
                        "Recording started for {} source(s): {:?}",
                        session.files().len(),
                        session.files()
                    );
                    overview.set_text(&format!(
                        "Recording {} synchronized files",
                        session.files().len()
                    ));
                    *recording.borrow_mut() = Some(session);
                    record_button_action.set_label("Stop production recording");
                    control_panel.set_sensitive(false);
                    source_enabled.set_sensitive(false);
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
        let grid_recording = grid_recording.clone();
        let tiles = tiles.clone();
        let output_path = output_path.clone();
        let clock = clock.clone();
        let shared_base_time = shared_base_time;
        let grid_record_button = grid_record_button.clone();
        let record_button = record_button.clone();
        let source_enabled = source_enabled.clone();
        let control_panel = control_panel.clone();
        let overview = overview.clone();
        let window = window.clone();
        let grid_record_button_action = grid_record_button.clone();
        grid_record_button.connect_clicked(move |_| {
            log::info!("Grid recording button clicked");
            if grid_recording.borrow().is_some() {
                let result = grid_recording
                    .borrow_mut()
                    .as_mut()
                    .map(crate::actions::grid_recording::finish);
                match result {
                    Some(Ok(file)) => {
                        grid_recording.borrow_mut().take();
                        overview.set_text(&format!("Grid timing test saved: {}", file.display()));
                        grid_record_button_action.set_label("Start grid test");
                        record_button.set_sensitive(true);
                        source_enabled.set_sensitive(true);
                        control_panel.set_sensitive(source_enabled.is_active());
                    }
                    Some(Err(error)) => {
                        log::error!("Grid test finalization failed: {error}");
                        overview.set_text(&format!("Grid stop failed; see error: {error}"));
                        file_menu::show_error(&window, &error);
                    }
                    None => {}
                }
                return;
            }
            if recording.borrow().is_some() {
                overview.set_text("Stop production recording before starting a grid test.");
                return;
            }
            let tiles_ref = tiles.borrow();
            let inputs = tiles_ref
                .iter()
                .filter(|tile| tile.enabled)
                .map(|tile| {
                    let runtime = tile
                        .runtime
                        .as_ref()
                        .ok_or_else(|| format!("Source '{}' is unavailable", tile.label))?;
                    Ok(crate::actions::grid_recording::Source {
                        key: tile.label.clone(),
                        pipeline: runtime.pipeline.clone(),
                        tee: runtime.tee.clone(),
                        is_audio: tile.meter.is_some(),
                    })
                })
                .collect::<Result<Vec<_>, String>>();
            let inputs = match inputs {
                Ok(inputs) => inputs,
                Err(error) => {
                    overview.set_text(&error);
                    return;
                }
            };
            match crate::actions::grid_recording::start(
                &inputs,
                PathBuf::from(output_path.text().as_str()),
                &clock,
                shared_base_time,
            ) {
                Ok(session) => {
                    log::info!(
                        "Grid recording started for {} source(s): {}",
                        inputs.len(),
                        session.file().display()
                    );
                    overview.set_text(&format!(
                        "Recording grid sync test: {}",
                        session.file().display()
                    ));
                    *grid_recording.borrow_mut() = Some(session);
                    grid_record_button_action.set_label("Stop grid test");
                    record_button.set_sensitive(false);
                    source_enabled.set_sensitive(false);
                    control_panel.set_sensitive(false);
                }
                Err(error) => {
                    log::error!("Could not start grid test: {error}");
                    overview.set_text(&format!("Could not start grid test: {error}"));
                    file_menu::show_error(&window, &error);
                }
            }
        });
    }

    {
        let sources = available_sources.clone();
        let source_model = source_model.clone();
        let overview = overview.clone();
        let recording = recording.clone();
        let grid_recording = grid_recording.clone();
        refresh_button.connect_clicked(move |_| {
            if recording.borrow().is_some() || grid_recording.borrow().is_some() {
                overview.set_text("Stop recording before refreshing sources.");
                return;
            }
            let updated = sources::discover_sources();
            update_available_source_list(&source_model, &sources, updated);
            overview.set_text("Source list refreshed. Existing previews keep running.");
        });
    }

    window.connect_close_request({
        let recording = recording.clone();
        let grid_recording = grid_recording.clone();
        let tiles = tiles.clone();
        move |_| {
            log::info!("Application window close requested");
            if let Some(mut session) = recording.borrow_mut().take() {
                if let Err(error) = recording_actions::finish(&mut session) {
                    log::error!("Could not finalize recording during shutdown: {error}");
                }
            }
            if let Some(mut session) = grid_recording.borrow_mut().take()
                && let Err(error) = crate::actions::grid_recording::finish(&mut session)
            {
                log::error!("Could not finalize grid test during shutdown: {error}");
            }
            for tile in tiles.borrow_mut().drain(..) {
                stop_source_tile(tile);
            }
            glib::Propagation::Proceed
        }
    });

    file_menu::install(
        app,
        &window,
        Rc::new({
            let tiles = tiles.clone();
            let recording = recording.clone();
            move |path| {
                if recording.borrow().is_some() {
                    return Err("Stop recording before saving a session.".into());
                }
                let saved_sources = tiles
                    .borrow()
                    .iter()
                    .map(snapshot_source)
                    .collect::<Vec<_>>();
                SessionFile::new(saved_sources).write(&path)
            }
        }),
        Rc::new({
            let window = window.clone();
            let tiles = tiles.clone();
            let grid = grid.clone();
            let active_source_model = active_source_model.clone();
            let active_source_selector = active_source_selector.clone();
            let source_enabled = source_enabled.clone();
            let control_panel = control_panel.clone();
            let sources = available_sources.clone();
            let source_model = source_model.clone();
            let monitor_selector = monitor_selector.clone();
            let recording = recording.clone();
            let grid_recording = grid_recording.clone();
            let overview = overview.clone();
            let clock = clock.clone();
            move |path| {
                if recording.borrow().is_some() || grid_recording.borrow().is_some() {
                    return Err("Stop recording before loading a session.".into());
                }
                let saved_session = SessionFile::read(&path)?;
                let discovered = sources::discover_sources();
                update_available_source_list(&source_model, &sources, discovered.clone());

                for tile in tiles.borrow_mut().drain(..) {
                    stop_source_tile(tile);
                }
                while let Some(child) = grid.first_child() {
                    grid.remove(&child);
                }

                let mut restored_tiles = Vec::new();
                let mut failures = Vec::new();
                for mut saved in saved_session.sources {
                    let source = discovered
                        .iter()
                        .find(|source| saved.matches(source))
                        .cloned();
                    let Some(mut source) = source else {
                        saved.enabled = false;
                        restored_tiles.push(create_source_tile(
                            None,
                            saved,
                            None,
                            None,
                            "Unavailable · source not found".into(),
                            &clock,
                            shared_base_time,
                        )?);
                        continue;
                    };
                    let mode = selected_camera_mode(&source, &saved);
                    if saved.enabled {
                        apply_saved_controls(&source, &saved);
                        refresh_source_controls(&mut source);
                        match start_source_capture(
                            &source,
                            mode.as_ref(),
                            &clock,
                            shared_base_time,
                            saved.offset_ms,
                        ) {
                            Ok(capture) => match create_source_tile(
                                Some(source.clone()),
                                saved.clone(),
                                mode.clone(),
                                Some(capture),
                                "Starting…".into(),
                                &clock,
                                shared_base_time,
                            ) {
                                Ok(tile) => restored_tiles.push(tile),
                                Err(error) => {
                                    saved.enabled = false;
                                    failures.push(format!("{}: {error}", saved.label));
                                    restored_tiles.push(create_source_tile(
                                        Some(source),
                                        saved,
                                        mode,
                                        None,
                                        format!("Disabled · {error}"),
                                        &clock,
                                        shared_base_time,
                                    )?);
                                }
                            },
                            Err(error) => {
                                saved.enabled = false;
                                failures.push(format!("{}: {error}", saved.label));
                                restored_tiles.push(create_source_tile(
                                    Some(source),
                                    saved,
                                    mode,
                                    None,
                                    format!("Disabled · {error}"),
                                    &clock,
                                    shared_base_time,
                                )?);
                            }
                        }
                    } else {
                        restored_tiles.push(create_source_tile(
                            Some(source),
                            saved,
                            mode,
                            None,
                            "Source disabled".into(),
                            &clock,
                            shared_base_time,
                        )?);
                    }
                }

                let labels = restored_tiles
                    .iter()
                    .map(|tile| tile.label.clone())
                    .collect::<Vec<_>>();
                *tiles.borrow_mut() = restored_tiles;
                for index in 0..tiles.borrow().len() {
                    apply_saved_phone_controls(&tiles, index);
                }
                update_monitor_layout(
                    &grid,
                    &tiles.borrow(),
                    monitor_selector.selected(),
                    active_source_selector.selected() as usize,
                );
                sync_active_source_list(&active_source_model, &labels);
                if labels.is_empty() {
                    source_enabled.set_active(false);
                    control_panel.set_sensitive(false);
                    while let Some(child) = control_panel.first_child() {
                        control_panel.remove(&child);
                    }
                } else {
                    active_source_selector.set_selected(0);
                    let enabled = tiles.borrow()[0].enabled;
                    source_enabled.set_active(enabled);
                    control_panel.set_sensitive(enabled);
                    build_active_source_controls(&control_panel, &tiles, 0, &recording);
                }
                grid.show();
                let summary = format!(
                    "Loaded {} source(s) from session version {}.",
                    labels.len(),
                    saved_session.version
                );
                overview.set_text(&if failures.is_empty() {
                    summary
                } else {
                    format!("{summary} Some sources could not be started and are disabled.")
                });
                if !failures.is_empty() {
                    file_menu::show_error(
                        &window,
                        &format!(
                            "Some session sources could not be started:\n{}",
                            failures.join("\n")
                        ),
                    );
                }
                Ok(())
            }
        }),
    );

    window.present();
    log::info!("Main application window presented");
}

fn create_source_tile(
    source: Option<SourceKind>,
    saved: SavedSource,
    active_mode: Option<sources::v4l2::CameraMode>,
    capture: Option<sources::gstreamer::Capture>,
    initial_status: String,
    clock: &gst::Clock,
    shared_base_time: gst::ClockTime,
) -> Result<SourceTile, String> {
    let label = source
        .as_ref()
        .map(SourceKind::label)
        .unwrap_or_else(|| saved.label.clone());
    let key = saved.key();
    let latest = Arc::new(Mutex::new(Some(SourceUpdate {
        frame: None,
        pts_ns: None,
        running_time_ns: None,
        level: None,
        status: initial_status.clone(),
    })));
    let stop = Arc::new(AtomicBool::new(false));
    let is_audio = capture
        .as_ref()
        .map(|capture| capture.is_audio)
        .unwrap_or_else(|| saved.source_type == "jack_audio");
    let phonecam_controls = capture
        .as_ref()
        .map(|capture| capture.phonecam_controls.clone())
        .unwrap_or_default();
    let (runtime, worker, enabled) = if let Some(capture) = capture {
        let worker = match start_preview_worker(
            &key,
            &label,
            capture.is_audio,
            capture.sink,
            capture.runtime.pipeline.clone(),
            latest.clone(),
            stop.clone(),
        ) {
            Ok(worker) => worker,
            Err(error) => {
                capture.runtime.stop(&label);
                return Err(error);
            }
        };
        (Some(capture.runtime), Some(worker), true)
    } else {
        (None, None, false)
    };

    let picture = if is_audio || !enabled {
        None
    } else {
        let picture = Picture::new();
        picture.set_can_shrink(true);
        picture.set_hexpand(true);
        picture.set_vexpand(true);
        Some(picture)
    };
    let meter = (is_audio && enabled).then(|| {
        let meter = ProgressBar::new();
        meter.set_show_text(true);
        meter
    });
    let status = Label::new(Some(&initial_status));
    status.set_halign(gtk4::Align::Start);
    status.add_css_class("dim-label");
    let timeline = Label::new(Some("Waiting for first buffer"));
    timeline.set_halign(gtk4::Align::Start);
    timeline.add_css_class("monospace");

    let content = GtkBox::new(Orientation::Vertical, 8);
    let health_indicator = Label::new(Some(&format!("●  {label} · initializing")));
    health_indicator.set_halign(gtk4::Align::Start);
    health_indicator.add_css_class("health-indicator");
    content.append(&health_indicator);
    health_indicator.set_visible(false);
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

    let effective_offset_ms = if enabled { saved.offset_ms } else { 0 };
    Ok(SourceTile {
        frame,
        key,
        label,
        kind: source,
        saved,
        effective_offset_ms,
        enabled,
        active_mode,
        stop,
        runtime,
        worker,
        phonecam_controls,
        latest,
        clock: clock.clone(),
        shared_base_time,
        picture,
        status,
        timeline,
        meter,
        health_indicator,
    })
}

fn selected_camera_mode(
    source: &SourceKind,
    saved: &SavedSource,
) -> Option<sources::v4l2::CameraMode> {
    let modes = match source {
        SourceKind::Camera { modes, .. } => modes,
        _ => return None,
    };
    saved
        .camera_mode
        .as_ref()
        .filter(|saved_mode| modes.contains(saved_mode))
        .cloned()
        .or_else(|| modes.first().cloned())
}

fn start_source_capture(
    source: &SourceKind,
    mode: Option<&sources::v4l2::CameraMode>,
    clock: &gst::Clock,
    shared_base_time: gst::ClockTime,
    offset_ms: i64,
) -> Result<sources::gstreamer::Capture, String> {
    let capture = if let Some(mode) = mode
        && matches!(source, SourceKind::Camera { .. })
    {
        sources::gstreamer::start_capture_with_mode(source, mode, clock, shared_base_time)
    } else {
        sources::gstreamer::start_capture(source, clock, shared_base_time)
    }?;
    capture.runtime.set_offset_ms(offset_ms);
    Ok(capture)
}

fn apply_saved_controls(source: &SourceKind, saved: &SavedSource) {
    let (path, controls) = match source {
        SourceKind::Camera { path, controls, .. } => (path, controls),
        _ => return,
    };
    let available = controls
        .iter()
        .map(|control| control.id.as_str())
        .collect::<std::collections::HashSet<_>>();
    for (id, value) in ordered_saved_controls(&saved.controls) {
        if available.contains(id) {
            sources::v4l2::set_control(path, id, value);
        }
    }
}

fn apply_saved_phone_controls(tiles: &Rc<RefCell<Vec<SourceTile>>>, index: usize) {
    let tiles = tiles.borrow();
    let Some(tile) = tiles.get(index) else {
        return;
    };
    let Some(runtime) = tile
        .runtime
        .as_ref()
        .and_then(|runtime| runtime.phonecam.as_ref())
    else {
        return;
    };
    if tile.saved.phone_controls.contains_key("reset") {
        sources::phonecam::send_control(runtime, "reset");
        return;
    }
    let manual_exposure = tile
        .saved
        .phone_controls
        .get("auto_exposure")
        .is_some_and(|value| value == "manual");
    let manual_white_balance = tile
        .saved
        .phone_controls
        .get("awb")
        .is_some_and(|value| value == "off");
    if tile.saved.phone_controls.contains_key("reset") {
        sources::phonecam::send_control(runtime, "reset");
    }
    if let Some(mode) = tile.saved.phone_controls.get("auto_exposure") {
        if mode == "manual" {
            sources::phonecam::send_control(runtime, "auto_exposure manual");
        } else {
            sources::phonecam::send_control(runtime, &format!("auto_exposure {mode}"));
        }
    } else if !manual_exposure {
        sources::phonecam::send_control(runtime, "auto_exposure 0");
    }
    if let Some(mode) = tile.saved.phone_controls.get("af") {
        sources::phonecam::send_control(runtime, &format!("af {mode}"));
    } else if !tile.saved.phone_controls.contains_key("focus") {
        sources::phonecam::send_control(runtime, "af continuous");
    }
    if let Some(mode) = tile.saved.phone_controls.get("awb") {
        sources::phonecam::send_control(runtime, &format!("awb {mode}"));
    } else {
        sources::phonecam::send_control(runtime, "awb auto");
    }
    for key in [
        "auto_exposure",
        "iso",
        "exposure",
        "af",
        "focus",
        "awb",
        "wb_temp",
        "wb_tint",
        "zoom",
        "scene",
        "effect",
        "torch",
    ] {
        if matches!(key, "iso" | "exposure") && !manual_exposure {
            continue;
        }
        if matches!(key, "wb_temp" | "wb_tint") && !manual_white_balance {
            continue;
        }
        if let Some(value) = tile.saved.phone_controls.get(key) {
            if matches!(key, "auto_exposure" | "af" | "awb") || (key == "reset") {
                continue;
            }
            sources::phonecam::send_control(runtime, &format!("{key} {value}"));
        }
    }
}

fn ordered_saved_controls(controls: &std::collections::BTreeMap<String, i64>) -> Vec<(&str, i64)> {
    controls
        .iter()
        .filter(|(id, _)| is_automatic_control(id))
        .chain(controls.iter().filter(|(id, _)| !is_automatic_control(id)))
        .map(|(id, value)| (id.as_str(), *value))
        .collect()
}

fn is_automatic_control(id: &str) -> bool {
    matches!(
        id,
        "white_balance_automatic"
            | "exposure_auto"
            | "auto_exposure"
            | "focus_auto"
            | "autofocus"
            | "focus_automatic_continuous"
    )
}

fn refresh_source_controls(source: &mut SourceKind) {
    if let SourceKind::Camera { path, controls, .. } = source {
        *controls = sources::v4l2::probe_controls(path);
    }
}

fn build_active_source_controls(
    panel: &GtkBox,
    tiles: &Rc<RefCell<Vec<SourceTile>>>,
    index: usize,
    recording: &Rc<RefCell<Option<recording_actions::Session>>>,
) {
    let selected_source = {
        let active_tiles = tiles.borrow();
        active_tiles.get(index).map(|tile| {
            (
                tile.kind.clone(),
                tile.active_mode.clone(),
                tile.enabled,
                tile.label.clone(),
            )
        })
    };
    let Some((source, active_mode, enabled, label)) = selected_source else {
        return;
    };
    while let Some(child) = panel.first_child() {
        panel.remove(&child);
    }
    if !enabled {
        if let Some(source) = source.as_ref() {
            if let SourceKind::Camera {
                path,
                name,
                modes,
                controls,
            } = source
            {
                let mut controls = controls.clone();
                if let Some(tile) = tiles.borrow().get(index) {
                    for control in &mut controls {
                        if let Some(value) = tile.saved.controls.get(&control.id) {
                            control.value = *value;
                        }
                    }
                }
                let display_source = SourceKind::Camera {
                    path: path.clone(),
                    name: name.clone(),
                    modes: modes.clone(),
                    controls,
                };
                let saved_controls_panel = GtkBox::new(Orientation::Vertical, 6);
                sources::controls::build_source_controls_with_sender(
                    &saved_controls_panel,
                    &display_source,
                    active_mode.as_ref(),
                    |_| {},
                    None,
                    None,
                    None,
                    None,
                );
                saved_controls_panel.set_sensitive(false);
                panel.append(&saved_controls_panel);
            } else {
                panel.append(&Label::new(Some(&format!(
                    "{} is disabled. Its settings will be restored when reactivated.",
                    label
                ))));
            }
        }
        append_source_offset_control(panel, tiles, index);
        if source.is_none() {
            panel.append(&Label::new(Some("Source is not currently available.")));
        }
        return;
    }
    let Some(source) = source else {
        append_source_offset_control(panel, tiles, index);
        panel.append(&Label::new(Some(&format!("{label} is unavailable."))));
        return;
    };
    let tiles = tiles.clone();
    let recording = recording.clone();
    let mode_tiles = tiles.clone();
    let mode_recording = recording.clone();
    let phonecam_controls = tiles
        .borrow()
        .get(index)
        .map(|tile| tile.phonecam_controls.clone())
        .unwrap_or_default();
    let send_control: sources::controls::ControlSender = Rc::new({
        let tiles = tiles.clone();
        move |key: &str, value: &str| {
            let selected = index;
            let mut tiles_ref = tiles.borrow_mut();
            let Some(tile) = tiles_ref.get_mut(selected) else {
                return;
            };
            if key == "reset" {
                tile.saved.phone_controls.clear();
            }
            if value.is_empty() {
                tile.saved.phone_controls.remove(key);
            } else {
                tile.saved
                    .phone_controls
                    .insert(key.to_string(), value.to_string());
                if matches!(key, "wb_temp" | "wb_tint") {
                    tile.saved.phone_controls.insert("awb".into(), "off".into());
                }
                if key == "auto_exposure" && value != "manual" {
                    tile.saved.phone_controls.remove("iso");
                    tile.saved.phone_controls.remove("exposure");
                }
                if key == "af" && value != "off" {
                    tile.saved.phone_controls.remove("focus");
                }
                if key == "awb" && value != "off" {
                    tile.saved.phone_controls.remove("wb_temp");
                    tile.saved.phone_controls.remove("wb_tint");
                }
                if key == "auto_exposure" && value != "manual" {
                    tile.saved.phone_controls.remove("iso");
                    tile.saved.phone_controls.remove("exposure");
                }
            }
            let runtime = tile
                .runtime
                .as_ref()
                .and_then(|runtime| runtime.phonecam.as_ref());
            let Some(runtime) = runtime else {
                log::debug!("Ignoring camera control '{key}': no live Android camera stream");
                return;
            };
            let command = if value.is_empty() {
                key.to_string()
            } else {
                format!("{key} {value}")
            };
            sources::phonecam::send_control(runtime, &command);
        }
    });
    let phonecam_settings = tiles
        .borrow()
        .get(index)
        .map(|tile| tile.saved.phone_controls.clone())
        .unwrap_or_default();
    let save_v4l2_control: Rc<dyn Fn(&str, i64)> = Rc::new({
        let tiles = tiles.clone();
        move |id, value| {
            if let Some(tile) = tiles.borrow_mut().get_mut(index) {
                tile.saved.controls.insert(id.to_string(), value);
            }
        }
    });
    sources::controls::build_source_controls_with_sender(
        panel,
        &source,
        active_mode.as_ref(),
        move |mode| {
            if mode_recording.borrow().is_some() {
                log::warn!("Ignoring camera mode change while recording");
                return;
            }
            let mut active_tiles = mode_tiles.borrow_mut();
            let Some(tile) = active_tiles.get_mut(index) else {
                log::warn!("Could not apply camera mode: active source index {index} is invalid");
                return;
            };
            if tile.active_mode.as_ref() == Some(mode) {
                return;
            }
            if let Err(error) = restart_tile_for_mode(tile, mode) {
                log::error!("Could not apply camera mode to '{}': {error}", tile.label);
            }
        },
        Some(send_control),
        Some(&phonecam_controls),
        Some(&phonecam_settings),
        Some(save_v4l2_control),
    );
    append_source_offset_control(panel, &tiles, index);
}

fn append_source_offset_control(
    panel: &GtkBox,
    tiles: &Rc<RefCell<Vec<SourceTile>>>,
    index: usize,
) {
    let offset_row = GtkBox::new(Orientation::Horizontal, 8);
    let offset_label = Label::new(Some("Source offset (ms)"));
    offset_label.set_halign(gtk4::Align::Start);
    let offset = SpinButton::with_range(-600_000.0, 600_000.0, 1.0);
    let offset_value = tiles
        .borrow()
        .get(index)
        .map(|tile| tile.saved.offset_ms)
        .unwrap_or_default();
    offset.set_value(offset_value as f64);
    offset.set_tooltip_text(Some(
        "Positive delays this source. Relative offsets are normalized so the earliest source starts at zero.",
    ));
    offset.set_sensitive(true);
    offset.connect_value_changed({
        let tiles = tiles.clone();
        move |spin| {
            {
                if let Some(tile) = tiles.borrow_mut().get_mut(index) {
                    tile.saved.offset_ms = spin.value_as_int() as i64;
                }
            }
            apply_normalized_offsets(&mut tiles.borrow_mut());
        }
    });
    offset_row.append(&offset_label);
    offset_row.append(&offset);
    panel.append(&offset_row);
}

fn apply_normalized_offsets(tiles: &mut [SourceTile]) {
    let minimum = tiles
        .iter()
        .filter(|tile| tile.enabled)
        .map(|tile| tile.saved.offset_ms)
        .min()
        .unwrap_or(0);
    for tile in tiles {
        let effective_ms = if tile.enabled {
            crate::session::effective_offset_ms(tile.saved.offset_ms, minimum)
        } else {
            0
        };
        if effective_ms == tile.effective_offset_ms {
            continue;
        }
        if let Some(runtime) = tile.runtime.as_ref() {
            runtime.set_offset_ms(effective_ms);
        }
        tile.effective_offset_ms = effective_ms;
    }
}

fn restart_tile_for_mode(
    tile: &mut SourceTile,
    mode: &sources::v4l2::CameraMode,
) -> Result<(), String> {
    let Some(source) = tile.kind.clone() else {
        return Err(format!("Source '{}' is unavailable", tile.label));
    };
    let previous_mode = tile.active_mode.clone();
    tile.stop.store(true, Ordering::Relaxed);
    if let Some(worker) = tile.worker.take()
        && worker.join().is_err()
    {
        log::error!(
            "Preview worker for '{}' panicked during mode change",
            tile.label
        );
    }
    if let Some(runtime) = tile.runtime.take() {
        runtime.stop(&tile.label);
    }

    let capture = match sources::gstreamer::start_capture_with_mode(
        &source,
        mode,
        &tile.clock,
        tile.shared_base_time,
    ) {
        Ok(capture) => {
            tile.active_mode = Some(mode.clone());
            tile.saved.camera_mode = Some(mode.clone());
            capture
        }
        Err(error) => {
            log::warn!("Could not start camera mode {}: {error}", mode.label());
            let Some(previous_mode) = previous_mode.as_ref() else {
                tile.stop.store(false, Ordering::Relaxed);
                return Err(error);
            };
            match sources::gstreamer::start_capture_with_mode(
                &source,
                previous_mode,
                &tile.clock,
                tile.shared_base_time,
            ) {
                Ok(capture) => {
                    tile.active_mode = Some(previous_mode.clone());
                    tile.saved.camera_mode = Some(previous_mode.clone());
                    attach_capture_to_tile(
                        tile,
                        capture,
                        &format!("Mode failed; restored {}", previous_mode.label()),
                    )?;
                    return Err(format!(
                        "{error}; restored previous mode {}",
                        previous_mode.label()
                    ));
                }
                Err(restore_error) => {
                    tile.stop.store(false, Ordering::Relaxed);
                    set_update(
                        &tile.latest,
                        SourceUpdate {
                            frame: None,
                            pts_ns: None,
                            running_time_ns: None,
                            level: None,
                            status: format!("Camera restart failed: {restore_error}"),
                        },
                    );
                    return Err(format!(
                        "{error}; could not restore previous mode: {restore_error}"
                    ));
                }
            }
        }
    };

    attach_capture_to_tile(tile, capture, &format!("Restarted · {}", mode.label()))?;
    log::info!(
        "Restarted '{}' with camera mode {}",
        tile.label,
        mode.label()
    );
    Ok(())
}

fn attach_capture_to_tile(
    tile: &mut SourceTile,
    capture: sources::gstreamer::Capture,
    status: &str,
) -> Result<(), String> {
    capture.runtime.set_offset_ms(tile.effective_offset_ms);
    tile.stop.store(false, Ordering::Relaxed);
    let worker = match start_preview_worker(
        &tile.key,
        &tile.label,
        capture.is_audio,
        capture.sink,
        capture.runtime.pipeline.clone(),
        tile.latest.clone(),
        tile.stop.clone(),
    ) {
        Ok(worker) => worker,
        Err(error) => {
            capture.runtime.stop(&tile.label);
            return Err(error);
        }
    };
    tile.worker = Some(worker);
    tile.runtime = Some(capture.runtime);
    tile.phonecam_controls = capture.phonecam_controls;
    tile.enabled = true;
    tile.saved.enabled = true;
    set_update(
        &tile.latest,
        SourceUpdate {
            frame: None,
            pts_ns: None,
            running_time_ns: None,
            level: None,
            status: status.into(),
        },
    );
    Ok(())
}

fn start_preview_worker(
    key: &str,
    label: &str,
    is_audio: bool,
    sink: gst_app::AppSink,
    pipeline: gst::Pipeline,
    latest: Arc<Mutex<Option<SourceUpdate>>>,
    stop: Arc<AtomicBool>,
) -> Result<JoinHandle<()>, String> {
    let worker_latest = latest;
    let worker_stop = stop;
    let worker_pipeline = pipeline;
    let worker_label = label.to_string();
    thread::Builder::new()
        .name(format!("source-{}", key.replace([':', '/'], "-")))
        .spawn(move || {
            let mut last_frame = std::time::Instant::now();
            let mut fps_window_start = std::time::Instant::now();
            let mut fps_window_frames = 0_u32;
            let mut preview_fps = 0.0_f64;
            let mut last_fps_log = std::time::Instant::now();
            let mut logged_first_sample = false;
            while !worker_stop.load(Ordering::Relaxed) {
                if let Some(sample) = sink.try_pull_sample(gst::ClockTime::from_mseconds(100)) {
                    let now = std::time::Instant::now();
                    last_frame = now;
                    fps_window_frames += 1;
                    let fps_window_elapsed = now.duration_since(fps_window_start);
                    if fps_window_elapsed >= Duration::from_secs(1) {
                        preview_fps = fps_window_frames as f64 / fps_window_elapsed.as_secs_f64();
                        fps_window_frames = 0;
                        fps_window_start = now;
                        if now.duration_since(last_fps_log) >= Duration::from_secs(5) {
                            log::info!(
                                "Preview sample rate for '{worker_label}': {preview_fps:.1} fps"
                            );
                            last_fps_log = now;
                        }
                    }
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
                                status: format!("Live · {worker_label}"),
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
                                status: format!("Live · {width}×{height} · {preview_fps:.1} fps"),
                            },
                        );
                    }
                } else {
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
                    if last_frame.elapsed() > Duration::from_secs(5) {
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
            }
            log::debug!("Preview worker for '{worker_label}' stopped");
        })
        .map_err(|error| error.to_string())
}

fn set_update(latest: &Arc<Mutex<Option<SourceUpdate>>>, update: SourceUpdate) {
    if let Ok(mut slot) = latest.lock() {
        *slot = Some(update);
    }
}

fn active_source_labels(tiles: &Rc<RefCell<Vec<SourceTile>>>) -> Vec<String> {
    tiles
        .borrow()
        .iter()
        .map(|tile| tile.label.clone())
        .collect()
}

fn snapshot_source(tile: &SourceTile) -> SavedSource {
    let mut saved = tile.saved.clone();
    saved.enabled = tile.enabled;
    if let Some(mode) = &tile.active_mode {
        saved.camera_mode = Some(mode.clone());
    }
    // The live device is authoritative only while capture is active. Once
    // stopped, probing may return driver defaults and overwrite the values
    // captured when the source was disabled.
    if let Some(SourceKind::Camera { path, .. }) = &tile.kind {
        for control in sources::v4l2::probe_controls(path) {
            if tile.enabled || !saved.controls.contains_key(&control.id) {
                saved.controls.insert(control.id, control.value);
            }
        }
    }
    saved
}

fn update_available_source_list(
    model: &StringList,
    sources: &Rc<RefCell<Vec<SourceKind>>>,
    updated: Vec<SourceKind>,
) {
    log::info!(
        "Refreshed available source list: {} source(s)",
        updated.len()
    );
    model.splice(0, model.n_items(), &[]);
    for source in &updated {
        model.append(&source.label());
    }
    *sources.borrow_mut() = updated;
}

fn attach_tile_frame(grid: &gtk4::Grid, position: usize, frame: &Frame) {
    let column = (position % 2) as i32;
    let row = (position / 2) as i32;
    grid.attach(frame, column, row, 1, 1);
}

fn stop_tile_capture(tile: &mut SourceTile) {
    tile.stop.store(true, Ordering::Relaxed);
    if let Some(worker) = tile.worker.take()
        && worker.join().is_err()
    {
        log::error!("Preview worker for '{}' panicked", tile.label);
    }
    if let Some(runtime) = tile.runtime.take() {
        runtime.stop(&tile.label);
    }
    tile.enabled = false;
    tile.saved.enabled = false;
}

fn sync_active_source_list(model: &StringList, labels: &[String]) {
    model.splice(0, model.n_items(), &[]);
    for label in labels {
        model.append(label);
    }
}

fn stop_source_tile(tile: SourceTile) {
    log::info!("Stopping active source '{}'", tile.label);
    let mut tile = tile;
    stop_tile_capture(&mut tile);
    log::info!("Stopped active source '{}'", tile.label);
}

fn update_monitor_layout(grid: &gtk4::Grid, tiles: &[SourceTile], mode: u32, selected: usize) {
    while let Some(child) = grid.first_child() {
        grid.remove(&child);
    }
    for (index, tile) in tiles.iter().enumerate() {
        let health_only = mode == 2;
        if let Some(picture) = &tile.picture {
            picture.set_visible(!health_only);
        }
        if let Some(meter) = &tile.meter {
            meter.set_visible(!health_only);
        }
        tile.status.set_visible(!health_only);
        tile.timeline.set_visible(!health_only);
        tile.health_indicator.set_visible(health_only);
        let show_tile = match mode {
            1 => index == selected,
            _ => true,
        };
        if !show_tile {
            continue;
        }
        if mode == 1 {
            grid.attach(&tile.frame, 0, 0, 1, 1);
        } else {
            attach_tile_frame(grid, index, &tile.frame);
        }
    }
    grid.show();
}

#[cfg(test)]
mod tests {
    use super::ordered_saved_controls;
    use std::collections::BTreeMap;

    #[test]
    fn automatic_focus_is_applied_before_manual_focus() {
        let controls = BTreeMap::from([
            ("focus_absolute".into(), 140),
            ("focus_automatic_continuous".into(), 0),
        ]);
        let ordered = ordered_saved_controls(&controls);

        assert_eq!(
            ordered,
            [("focus_automatic_continuous", 0), ("focus_absolute", 140)]
        );
    }
}
