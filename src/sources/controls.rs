use std::cell::RefCell;
use std::rc::Rc;

use gtk4::{
    Box as GtkBox, Button, CheckButton, DropDown, Label, Orientation, Scale, StringList, prelude::*,
};

use crate::sources::{
    SourceKind, phonecam,
    v4l2::{self, CameraMode},
};

/// Callback used to send a control command to a live source (e.g. the Android
/// camera companion app). Receives the command key and its string value.
pub type ControlSender = Rc<dyn Fn(&str, &str)>;

pub fn build_source_controls_with_sender(
    panel: &GtkBox,
    source: &SourceKind,
    active_mode: Option<&CameraMode>,
    on_mode_changed: impl Fn(&CameraMode) + 'static,
    send_control: Option<ControlSender>,
    phonecam_controls: Option<&phonecam::CameraControls>,
    phonecam_settings: Option<&std::collections::BTreeMap<String, String>>,
    save_v4l2_control: Option<Rc<dyn Fn(&str, i64)>>,
    on_jack_channels_changed: impl Fn(u32) + 'static,
) {
    while let Some(child) = panel.first_child() {
        panel.remove(&child);
    }
    match source {
        SourceKind::Camera {
            path,
            controls,
            modes,
            ..
        } => {
            let title = Label::new(Some("Camera controls"));
            title.add_css_class("heading");
            title.set_halign(gtk4::Align::Start);
            panel.append(&title);

            if !modes.is_empty() {
                let formats = modes.iter().map(|mode| mode.format.clone()).fold(
                    Vec::<String>::new(),
                    |mut formats, format| {
                        if !formats.contains(&format) {
                            formats.push(format);
                        }
                        formats
                    },
                );
                let format_refs = formats.iter().map(String::as_str).collect::<Vec<_>>();
                let format_selector = DropDown::new(
                    Some(StringList::new(&format_refs)),
                    None::<gtk4::Expression>,
                );
                let fps_model = StringList::new(&[]);
                let fps_selector = DropDown::new(Some(fps_model.clone()), None::<gtk4::Expression>);
                let resolution_model = StringList::new(&[]);
                let resolution_selector =
                    DropDown::new(Some(resolution_model.clone()), None::<gtk4::Expression>);
                let mode_row = GtkBox::new(Orientation::Horizontal, 8);
                mode_row.append(&Label::new(Some("Stream mode")));
                mode_row.append(&format_selector);
                mode_row.append(&Label::new(Some("FPS")));
                mode_row.append(&fps_selector);
                mode_row.append(&Label::new(Some("Resolution")));
                mode_row.append(&resolution_selector);
                panel.append(&mode_row);
                format_selector.set_tooltip_text(Some(
                    "Choose a pixel format to filter the available frame rates and resolutions.",
                ));
                fps_selector.set_tooltip_text(Some(
                    "Choose a frame rate available for the selected pixel format.",
                ));
                resolution_selector.set_tooltip_text(Some(
                    "Apply an available format, frame rate, and resolution to the active camera.",
                ));

                let current_mode = active_mode.cloned();
                if let Some(format_index) = current_mode
                    .as_ref()
                    .and_then(|mode| formats.iter().position(|format| format == &mode.format))
                {
                    format_selector.set_selected(format_index as u32);
                }
                let selected_mode = Rc::new(RefCell::new(current_mode));
                refresh_fps_selector(
                    &fps_model,
                    &fps_selector,
                    modes,
                    formats
                        .get(format_selector.selected() as usize)
                        .map(String::as_str),
                    selected_mode.borrow().as_ref(),
                );
                let apply_mode: Rc<dyn Fn(&CameraMode)> = Rc::new(on_mode_changed);
                let update_resolutions: Rc<dyn Fn()> = {
                    let modes = modes.to_vec();
                    let formats = formats.clone();
                    let format_selector = format_selector.clone();
                    let fps_selector = fps_selector.clone();
                    let resolution_model = resolution_model.clone();
                    let resolution_selector = resolution_selector.clone();
                    let selected_mode = selected_mode.clone();
                    let apply_mode = apply_mode.clone();
                    Rc::new(move || {
                        let visible_modes = filtered_camera_modes(
                            &modes,
                            formats
                                .get(format_selector.selected() as usize)
                                .map(String::as_str),
                            fps_selector.selected() as usize,
                        );
                        let labels = visible_modes
                            .iter()
                            .map(CameraMode::label)
                            .collect::<Vec<_>>();
                        let refs = labels.iter().map(String::as_str).collect::<Vec<_>>();
                        resolution_model.splice(0, resolution_model.n_items(), &refs);
                        let current_mode = selected_mode.borrow().clone();
                        let selected_index = current_mode
                            .as_ref()
                            .and_then(|selected| {
                                visible_modes.iter().position(|mode| mode == selected)
                            })
                            .unwrap_or(0);
                        if let Some(mode) = visible_modes.get(selected_index) {
                            *selected_mode.borrow_mut() = Some(mode.clone());
                            resolution_selector.set_selected(selected_index as u32);
                            apply_mode(mode);
                        } else {
                            resolution_selector.set_selected(selected_index as u32);
                        }
                        log::debug!(
                            "Filtered {} V4L2 mode(s) for format {:?} at {:?} fps",
                            visible_modes.len(),
                            visible_modes.first().map(|mode| mode.format.as_str()),
                            visible_modes.first().map(|mode| mode.fps)
                        );
                    })
                };
                update_resolutions();
                format_selector.connect_selected_notify({
                    let fps_model = fps_model.clone();
                    let fps_selector = fps_selector.clone();
                    let modes = modes.to_vec();
                    let formats = formats.clone();
                    let selected_mode = selected_mode.clone();
                    let update_resolutions = update_resolutions.clone();
                    move |selector| {
                        let preferred = selected_mode.borrow().clone();
                        refresh_fps_selector(
                            &fps_model,
                            &fps_selector,
                            &modes,
                            formats
                                .get(selector.selected() as usize)
                                .map(String::as_str),
                            preferred.as_ref(),
                        );
                        update_resolutions();
                    }
                });
                fps_selector.connect_selected_notify({
                    let update_resolutions = update_resolutions.clone();
                    move |_| update_resolutions()
                });
                resolution_selector.connect_selected_notify({
                    let modes = modes.to_vec();
                    let formats = formats.clone();
                    let format_selector = format_selector.clone();
                    let fps_selector = fps_selector.clone();
                    let selected_mode = selected_mode.clone();
                    let apply_mode = apply_mode.clone();
                    move |selector| {
                        let visible_modes = filtered_camera_modes(
                            &modes,
                            formats
                                .get(format_selector.selected() as usize)
                                .map(String::as_str),
                            fps_selector.selected() as usize,
                        );
                        if let Some(mode) = visible_modes.get(selector.selected() as usize) {
                            *selected_mode.borrow_mut() = Some(mode.clone());
                            apply_mode(mode);
                        }
                    }
                });
            }

            let mut automatic_controls = Vec::new();
            let mut manual_sliders = Vec::new();
            let has_auto_white_balance = controls
                .iter()
                .any(|control| control.id == "white_balance_automatic");
            let has_auto_exposure = controls
                .iter()
                .any(|control| is_exposure_auto_control(&control.id));
            let has_auto_focus = controls
                .iter()
                .any(|control| is_focus_auto_control(&control.id));
            for control in controls {
                let row = GtkBox::new(Orientation::Horizontal, 8);
                row.append(&Label::new(Some(&control.label)));
                let path = path.clone();
                let id = control.id.clone();
                if control.boolean {
                    let widget = CheckButton::with_label("enabled");
                    widget.set_active(control.value != 0);
                    widget.set_sensitive(!control.inactive && !control.read_only);
                    let control_name = control.id.clone();
                    let control_path = path.clone();
                    let save_control = save_v4l2_control.clone();
                    widget.connect_toggled(move |widget| {
                        let value = i32::from(widget.is_active());
                        log::debug!("Toggled V4L2 boolean control '{control_name}' to {value}");
                        if let Err(error) = v4l2::set_control(&control_path, &id, value.into()) {
                            log::warn!("Could not apply V4L2 control '{}': {error}", id);
                        }
                        if let Some(save) = &save_control {
                            save(&id, value.into());
                        }
                    });
                    if control.id == "white_balance_automatic" || is_focus_auto_control(&control.id)
                    {
                        automatic_controls.push((
                            control.id.clone(),
                            AutomaticControl::Boolean(widget.clone()),
                        ));
                    }
                    row.append(&widget);
                    if let Some(default) = control.default {
                        let reset = reset_button();
                        reset.set_sensitive(!control.inactive && !control.read_only);
                        let widget = widget.clone();
                        let path = path.clone();
                        let control_id = control.id.clone();
                        reset.connect_clicked(move |_| {
                            let default = default != 0;
                            if widget.is_active() == default {
                                if let Err(error) =
                                    v4l2::set_control(&path, &control_id, i64::from(default))
                                {
                                    log::warn!(
                                        "Could not reset V4L2 control '{control_id}': {error}"
                                    );
                                }
                            } else {
                                widget.set_active(default);
                            }
                        });
                        row.append(&reset);
                    }
                } else if !control.menu.is_empty() {
                    let names = control
                        .menu
                        .iter()
                        .map(|(_, name)| name.as_str())
                        .collect::<Vec<_>>();
                    let widget =
                        DropDown::new(Some(StringList::new(&names)), None::<gtk4::Expression>);
                    widget.set_selected(
                        control
                            .menu
                            .iter()
                            .position(|(value, _)| *value == control.value)
                            .unwrap_or(0) as u32,
                    );
                    widget.set_sensitive(!control.inactive && !control.read_only);
                    let values = control
                        .menu
                        .iter()
                        .map(|(value, _)| *value)
                        .collect::<Vec<_>>();
                    let control_id = id.clone();
                    let control_path = path.clone();
                    let save_control = save_v4l2_control.clone();
                    widget.connect_selected_notify(move |widget| {
                        if let Some(value) = values.get(widget.selected() as usize) {
                            log::debug!("Changed V4L2 menu control '{control_id}' to {value}");
                            if let Err(error) =
                                v4l2::set_control(&control_path, &control_id, *value)
                            {
                                log::warn!("Could not apply V4L2 control '{control_id}': {error}");
                            } else if let Some(save) = &save_control {
                                save(&control_id, *value);
                            }
                        }
                    });
                    if is_exposure_auto_control(&control.id) {
                        automatic_controls.push((
                            control.id.clone(),
                            AutomaticControl::Menu(
                                widget.clone(),
                                control.menu.iter().map(|(value, _)| *value).collect(),
                                manual_exposure_values(&control.menu),
                            ),
                        ));
                    }
                    if let Some(default) = control.default {
                        let reset = reset_button();
                        reset.set_sensitive(!control.inactive && !control.read_only);
                        let reset_widget = widget.clone();
                        let path = path.clone();
                        let control_id = control.id.clone();
                        let default_index =
                            control.menu.iter().position(|(value, _)| *value == default);
                        reset.connect_clicked(move |_| {
                            if let Some(index) = default_index {
                                if reset_widget.selected() == index as u32 {
                                    if let Err(error) =
                                        v4l2::set_control(&path, &control_id, default)
                                    {
                                        log::warn!(
                                            "Could not reset V4L2 control '{control_id}': {error}"
                                        );
                                    }
                                } else {
                                    reset_widget.set_selected(index as u32);
                                }
                            } else {
                                if let Err(error) = v4l2::set_control(&path, &control_id, default) {
                                    log::warn!(
                                        "Could not reset V4L2 control '{control_id}': {error}"
                                    );
                                }
                            }
                        });
                        row.append(&widget);
                        row.append(&reset);
                    } else {
                        row.append(&widget);
                    }
                } else if has_adjustable_range(control.minimum, control.maximum) {
                    let widget = gtk4::Scale::with_range(
                        Orientation::Horizontal,
                        control.minimum as f64,
                        control.maximum as f64,
                        control.step.max(1) as f64,
                    );
                    widget.set_hexpand(true);
                    widget.set_draw_value(true);
                    widget.set_digits(0);
                    widget.set_value(control.value.clamp(control.minimum, control.maximum) as f64);
                    let has_related_auto = match control.id.as_str() {
                        "white_balance_temperature" => has_auto_white_balance,
                        "exposure_absolute" | "exposure_time_absolute" => has_auto_exposure,
                        "focus_absolute" | "focus_position" => has_auto_focus,
                        _ => false,
                    };
                    widget.set_sensitive(!control.inactive && !control.read_only);
                    let minimum = control.minimum;
                    let maximum = control.maximum;
                    let step = control.step.max(1);
                    let control_id = id.clone();
                    let control_path = path.clone();
                    let save_control = save_v4l2_control.clone();
                    widget.connect_value_changed(move |widget| {
                        let value = quantize_control_value(widget.value(), minimum, maximum, step);
                        log::debug!("Changed V4L2 numeric control '{control_id}' to {value}");
                        if let Err(error) = v4l2::set_control(&control_path, &control_id, value) {
                            log::warn!("Could not apply V4L2 control '{control_id}': {error}");
                        } else if let Some(save) = &save_control {
                            save(&control_id, value);
                        }
                    });
                    if has_related_auto {
                        widget.set_sensitive(!control.read_only);
                    }
                    let reset_widget = if let Some(default) = control.default {
                        let reset = reset_button();
                        reset.set_sensitive(!control.inactive && !control.read_only);
                        let widget = widget.clone();
                        let path = path.clone();
                        let control_id = control.id.clone();
                        let minimum = control.minimum;
                        let maximum = control.maximum;
                        let step = control.step.max(1);
                        reset.connect_clicked(move |_| {
                            let default =
                                quantize_control_value(default as f64, minimum, maximum, step);
                            if widget.value() == default as f64 {
                                if let Err(error) = v4l2::set_control(&path, &control_id, default) {
                                    log::warn!(
                                        "Could not reset V4L2 control '{control_id}': {error}"
                                    );
                                }
                            } else {
                                widget.set_value(default as f64);
                            }
                        });
                        Some(reset)
                    } else {
                        None
                    };
                    manual_sliders.push((
                        control.id.clone(),
                        widget.clone(),
                        control.read_only,
                        reset_widget.clone(),
                        NumericControlConfig {
                            path: path.clone(),
                            id: control.id.clone(),
                            minimum: control.minimum,
                            maximum: control.maximum,
                            step: control.step.max(1),
                        },
                    ));
                    row.append(&widget);
                    if let Some(reset) = &reset_widget {
                        row.append(reset);
                    }
                } else {
                    let value = if control.minimum == control.maximum {
                        format!("fixed at {}", control.value)
                    } else {
                        format!(
                            "not adjustable (invalid range {}..{})",
                            control.minimum, control.maximum
                        )
                    };
                    row.append(&Label::new(Some(&value)));
                }
                let is_auto_dependent = matches!(
                    control.id.as_str(),
                    "white_balance_temperature"
                        | "exposure_absolute"
                        | "exposure_time_absolute"
                        | "focus_absolute"
                        | "focus_position"
                ) && ((control.id == "white_balance_temperature"
                    && has_auto_white_balance)
                    || (matches!(
                        control.id.as_str(),
                        "exposure_absolute" | "exposure_time_absolute"
                    ) && has_auto_exposure)
                    || (matches!(control.id.as_str(), "focus_absolute" | "focus_position")
                        && has_auto_focus));
                if control.inactive && !is_auto_dependent {
                    row.append(&Label::new(Some(
                        "inactive while related automatic mode is enabled",
                    )));
                }
                panel.append(&row);
            }
            let dependencies = [
                ("white_balance_automatic", "white_balance_temperature"),
                ("exposure_auto", "exposure_absolute"),
                ("exposure_auto", "exposure_time_absolute"),
                ("auto_exposure", "exposure_absolute"),
                ("auto_exposure", "exposure_time_absolute"),
                ("focus_auto", "focus_absolute"),
                ("focus_auto", "focus_position"),
                ("focus_automatic_continuous", "focus_absolute"),
                ("focus_automatic_continuous", "focus_position"),
                ("autofocus", "focus_absolute"),
                ("autofocus", "focus_position"),
            ];
            for (automatic_id, slider_id) in dependencies {
                let Some((_, controller)) =
                    automatic_controls.iter().find(|(id, _)| id == automatic_id)
                else {
                    continue;
                };
                let Some((_, slider, read_only, reset_button, config)) =
                    manual_sliders.iter().find(|(id, ..)| id == slider_id)
                else {
                    continue;
                };
                connect_automatic_dependency(
                    controller,
                    slider,
                    reset_button.as_ref(),
                    *read_only,
                    config,
                );
            }
        }
        SourceKind::PhoneCameraApp { .. } => {
            let title = Label::new(Some("Local Android camera app"));
            title.add_css_class("heading");
            title.set_halign(gtk4::Align::Start);
            panel.append(&title);
            panel.append(&Label::new(Some(
                "Uses Camera2 and the phone's H.264 encoder, up to 1080p30. The companion app will open on the phone and may ask for camera permission.",
            )));
            let Some(send) = send_control else {
                panel.append(&Label::new(Some(
                    "Enable the source to adjust ISO, exposure, focus, and white balance.",
                )));
                return;
            };
            let controls = phonecam_controls.cloned().unwrap_or_default();
            build_phonecam_controls(panel, &send, &controls, phonecam_settings);
        }
        SourceKind::PhoneDisplay { .. } => panel.append(&Label::new(Some(
            "scrcpy display mirroring; this source does not expose phone camera controls.",
        ))),
        SourceKind::Screen => panel.append(&Label::new(Some("X11 desktop capture (no PipeWire)."))),
        SourceKind::JackAudio { input, channels } => {
            let title = Label::new(Some(&format!("JACK audio input {input}")));
            title.add_css_class("heading");
            title.set_halign(gtk4::Align::Start);
            panel.append(&title);
            panel.append(&Label::new(Some(
                "Connect microphone or instrument outputs to this source's JACK input ports.",
            )));
            let model = StringList::new(&["Mono", "Stereo"]);
            let selector = DropDown::new(Some(model), None::<gtk4::Expression>);
            selector.set_selected(u32::from(*channels != 1));
            selector.set_tooltip_text(Some(
                "Choose the number of JACK input channels; changes restart this source.",
            ));
            let row = GtkBox::new(Orientation::Horizontal, 8);
            row.append(&Label::new(Some("Channels")));
            row.append(&selector);
            panel.append(&row);
            selector.connect_selected_notify(move |selector| {
                let channels = if selector.selected() == 0 { 1 } else { 2 };
                on_jack_channels_changed(channels);
            });
        }
    }
    panel.set_visible(true);
}

fn shutter_speeds(min_ns: i64, max_ns: i64) -> Vec<i64> {
    const STANDARD_SPEEDS_NS: [i64; 19] = [
        125_000,
        250_000,
        500_000,
        1_000_000,
        2_000_000,
        4_000_000,
        8_000_000,
        16_666_667,
        20_000_000,
        25_000_000,
        33_333_333,
        40_000_000,
        50_000_000,
        66_666_667,
        100_000_000,
        125_000_000,
        250_000_000,
        500_000_000,
        1_000_000_000,
    ];
    let minimum = min_ns.max(1);
    let maximum = max_ns.max(minimum);
    let speeds = STANDARD_SPEEDS_NS
        .into_iter()
        .filter(|speed| (minimum..=maximum).contains(speed))
        .collect::<Vec<_>>();
    if speeds.is_empty() {
        vec![minimum]
    } else {
        speeds
    }
}

fn format_shutter_speed(ns: i64) -> String {
    if ns >= 1_000_000_000 {
        let seconds = ns as f64 / 1_000_000_000.0;
        if seconds.fract() == 0.0 {
            format!("{seconds:.0}s")
        } else {
            format!("{seconds:.1}s")
        }
    } else {
        let denominator = (1_000_000_000.0 / ns as f64).round() as u64;
        format!("1/{denominator}")
    }
}

fn build_phonecam_controls(
    panel: &GtkBox,
    send: &ControlSender,
    controls: &phonecam::CameraControls,
    settings: Option<&std::collections::BTreeMap<String, String>>,
) {
    let settings = settings.cloned().unwrap_or_default();
    let settings = if settings.contains_key("reset") {
        std::collections::BTreeMap::new()
    } else {
        settings
    };
    if controls.is_empty() {
        panel.append(&Label::new(Some(
            "The phone did not report manual camera controls (older companion app).",
        )));
        return;
    }

    // Exposure: auto (EV compensation) vs manual ISO + shutter.
    if controls.iso.is_some() || controls.exposure.is_some() {
        let auto = CheckButton::with_label("Auto exposure");
        let manual_exposure = settings.contains_key("iso")
            || settings.contains_key("exposure")
            || settings
                .get("auto_exposure")
                .is_some_and(|value| value == "manual");
        auto.set_active(!manual_exposure);
        panel.append(&auto);
        if let Some((min, max, step)) = controls.ev {
            let row = GtkBox::new(Orientation::Horizontal, 8);
            row.append(&Label::new(Some("EV")));
            let scale = gtk4::Scale::with_range(
                Orientation::Horizontal,
                min as f64 * step,
                max as f64 * step,
                step,
            );
            scale.set_hexpand(true);
            scale.set_draw_value(true);
            scale.set_digits(1);
            let saved_ev = settings
                .get("auto_exposure")
                .and_then(|value| value.parse::<f64>().ok());
            scale.set_value(saved_ev.unwrap_or(0.0) * step);
            {
                let send = SendGuard(Rc::clone(send));
                scale.connect_value_changed(move |scale| {
                    let steps = (scale.value() / step).round() as i64;
                    send.send("auto_exposure", &steps.to_string());
                });
            }
            row.append(&scale);
            panel.append(&row);
            {
                let scale = scale.clone();
                let send = SendGuard(Rc::clone(send));
                auto.connect_toggled(move |button| {
                    scale.set_sensitive(button.is_active());
                    if button.is_active() {
                        send.send("auto_exposure", "0");
                    } else {
                        send.send("auto_exposure", "manual");
                    }
                });
            }
        }
        if let Some((min, max)) = controls.iso {
            let row = GtkBox::new(Orientation::Horizontal, 8);
            row.append(&Label::new(Some("ISO")));
            let scale = gtk4::Scale::with_range(
                Orientation::Horizontal,
                min as f64,
                max.max(min + 1) as f64,
                50.0,
            );
            scale.set_hexpand(true);
            scale.set_draw_value(true);
            scale.set_digits(0);
            scale.set_value(
                settings
                    .get("iso")
                    .and_then(|value| value.parse::<f64>().ok())
                    .unwrap_or(min as f64),
            );
            scale.set_sensitive(manual_exposure);
            {
                let send = SendGuard(Rc::clone(send));
                scale.connect_value_changed(move |scale| {
                    let iso = scale.value().round() as i64;
                    send.send("iso", &iso.to_string());
                });
            }
            row.append(&scale);
            panel.append(&row);
            auto.connect_toggled({
                let scale = scale.clone();
                move |button| {
                    scale.set_sensitive(!button.is_active());
                }
            });
        }
        if let Some((min, max)) = controls.exposure {
            let row = GtkBox::new(Orientation::Horizontal, 8);
            row.append(&Label::new(Some("Shutter")));
            let speeds = shutter_speeds(min, max);
            let scale = gtk4::Scale::with_range(
                Orientation::Horizontal,
                0.0,
                speeds.len().saturating_sub(1) as f64,
                1.0,
            );
            scale.set_hexpand(true);
            scale.set_draw_value(false);
            let initial_index = speeds
                .iter()
                .position(|speed| *speed == 20_000_000)
                .unwrap_or_else(|| speeds.len().saturating_sub(1) / 2);
            scale.set_value(
                settings
                    .get("exposure")
                    .and_then(|value| value.parse::<i64>().ok())
                    .and_then(|saved| speeds.iter().position(|speed| *speed == saved))
                    .unwrap_or(initial_index) as f64,
            );
            scale.set_sensitive(manual_exposure);
            scale.set_tooltip_text(Some("Choose a standard shutter speed"));
            let speed_label = Label::new(None);
            speed_label.set_width_chars(7);
            speed_label.set_xalign(1.0);
            scale.set_value(initial_index as f64);
            speed_label.set_text(&format_shutter_speed(speeds[initial_index]));
            {
                let send = SendGuard(Rc::clone(send));
                let speeds = speeds.clone();
                let speed_label = speed_label.clone();
                scale.connect_value_changed(move |scale| {
                    let index = (scale.value().round() as usize).min(speeds.len() - 1);
                    let speed = speeds[index];
                    speed_label.set_text(&format_shutter_speed(speed));
                    send.send("exposure", &speed.to_string());
                });
            }
            row.append(&scale);
            row.append(&speed_label);
            panel.append(&row);
            auto.connect_toggled({
                let scale = scale.clone();
                move |button| {
                    scale.set_sensitive(!button.is_active());
                }
            });
        }
    }

    // Focus: continuous AF vs manual distance.
    if let Some((min, max)) = controls.focus {
        let auto = CheckButton::with_label("Autofocus");
        let manual_focus = settings.contains_key("focus")
            || settings.get("af").is_some_and(|value| value == "off");
        auto.set_active(!manual_focus);
        panel.append(&auto);
        let row = GtkBox::new(Orientation::Horizontal, 8);
        row.append(&Label::new(Some("Focus")));
        let scale = gtk4::Scale::with_range(Orientation::Horizontal, min, max.max(min + 0.1), 0.1);
        scale.set_hexpand(true);
        scale.set_draw_value(true);
        scale.set_digits(1);
        scale.set_value(
            settings
                .get("focus")
                .and_then(|value| value.parse::<f64>().ok())
                .unwrap_or(min),
        );
        scale.set_sensitive(manual_focus);
        scale.set_tooltip_text(Some("Focus distance in diopters (1/m)"));
        {
            let send = SendGuard(Rc::clone(send));
            scale.connect_value_changed(move |scale| {
                let value = format!("{:.1}", scale.value());
                send.send("focus", &value);
            });
        }
        row.append(&scale);
        panel.append(&row);
        {
            let send = SendGuard(Rc::clone(send));
            let mode_send = send.clone();
            auto.connect_toggled({
                let scale = scale.clone();
                move |button| {
                    scale.set_sensitive(!button.is_active());
                    if button.is_active() {
                        mode_send.send("af", "continuous");
                    } else {
                        send.send("af", "off");
                    }
                }
            });
        }
    }

    // White balance: auto modes vs manual gains.
    if !controls.awb_modes.is_empty() {
        let names = controls
            .awb_modes
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>();
        let row = GtkBox::new(Orientation::Horizontal, 8);
        row.append(&Label::new(Some("White balance")));
        let selector = DropDown::new(Some(StringList::new(&names)), None::<gtk4::Expression>);
        if let Some(saved) = settings.get("awb")
            && let Some(position) = controls.awb_modes.iter().position(|mode| mode == saved)
        {
            selector.set_selected(position as u32);
        }
        {
            let modes = controls.awb_modes.clone();
            let send = SendGuard(Rc::clone(send));
            selector.connect_selected_notify(move |selector| {
                if let Some(mode) = modes.get(selector.selected() as usize) {
                    send.send("awb", mode);
                }
            });
        }
        row.append(&selector);
        panel.append(&row);
    }

    if controls.awb_modes.iter().any(|mode| mode == "off") {
        let row = GtkBox::new(Orientation::Horizontal, 8);
        row.append(&Label::new(Some("WB temperature")));
        let scale = gtk4::Scale::with_range(Orientation::Horizontal, 2000.0, 8000.0, 100.0);
        scale.set_hexpand(true);
        scale.set_draw_value(true);
        scale.set_digits(0);
        scale.set_value(6500.0);
        if let Some(value) = settings
            .get("wb_temp")
            .and_then(|value| value.parse::<f64>().ok())
        {
            scale.set_value(value);
        }
        scale.set_tooltip_text(Some(
            "Approximate manual white-balance temperature; moving this slider switches AWB off.",
        ));
        {
            let send = SendGuard(Rc::clone(send));
            scale.connect_value_changed(move |scale| {
                send.send("wb_temp", &(scale.value().round() as i32).to_string());
            });
        }
        row.append(&scale);
        panel.append(&row);

        let tint_row = GtkBox::new(Orientation::Horizontal, 8);
        tint_row.append(&Label::new(Some("Tint")));
        tint_row.append(&Label::new(Some("Green")));
        let tint = gtk4::Scale::with_range(Orientation::Horizontal, -100.0, 100.0, 1.0);
        tint.set_hexpand(true);
        tint.set_draw_value(true);
        tint.set_digits(0);
        tint.set_value(0.0);
        if let Some(value) = settings
            .get("wb_tint")
            .and_then(|value| value.parse::<f64>().ok())
        {
            tint.set_value(value);
        }
        tint.set_tooltip_text(Some(
            "Green ↔ magenta fine adjustment; moving this slider switches auto white balance off.",
        ));
        {
            let send = SendGuard(Rc::clone(send));
            tint.connect_value_changed(move |tint| {
                send.send("wb_tint", &(tint.value().round() as i32).to_string());
            });
        }
        tint_row.append(&tint);
        tint_row.append(&Label::new(Some("Magenta")));
        panel.append(&tint_row);
    }

    if let Some((min, max)) = controls.zoom {
        let row = GtkBox::new(Orientation::Horizontal, 8);
        row.append(&Label::new(Some("Zoom")));
        let scale = gtk4::Scale::with_range(Orientation::Horizontal, min, max.max(min + 0.1), 0.1);
        scale.set_hexpand(true);
        scale.set_draw_value(true);
        scale.set_digits(1);
        scale.set_value(
            settings
                .get("zoom")
                .and_then(|value| value.parse::<f64>().ok())
                .unwrap_or(min),
        );
        {
            let send = SendGuard(Rc::clone(send));
            scale.connect_value_changed(move |scale| {
                let value = format!("{:.1}", scale.value());
                send.send("zoom", &value);
            });
        }
        row.append(&scale);
        panel.append(&row);
    }

    if !controls.scene_modes.is_empty() {
        let names = controls
            .scene_modes
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>();
        let row = GtkBox::new(Orientation::Horizontal, 8);
        row.append(&Label::new(Some("Scene")));
        let selector = DropDown::new(Some(StringList::new(&names)), None::<gtk4::Expression>);
        if let Some(saved) = settings.get("scene")
            && let Some(position) = controls.scene_modes.iter().position(|mode| mode == saved)
        {
            selector.set_selected(position as u32);
        }
        {
            let modes = controls.scene_modes.clone();
            let send = SendGuard(Rc::clone(send));
            selector.connect_selected_notify(move |selector| {
                if let Some(mode) = modes.get(selector.selected() as usize) {
                    send.send("scene", mode);
                }
            });
        }
        row.append(&selector);
        panel.append(&row);
    }

    if !controls.effect_modes.is_empty() {
        let names = controls
            .effect_modes
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>();
        let row = GtkBox::new(Orientation::Horizontal, 8);
        row.append(&Label::new(Some("Effect")));
        let selector = DropDown::new(Some(StringList::new(&names)), None::<gtk4::Expression>);
        if let Some(saved) = settings.get("effect")
            && let Some(position) = controls.effect_modes.iter().position(|mode| mode == saved)
        {
            selector.set_selected(position as u32);
        }
        {
            let modes = controls.effect_modes.clone();
            let send = SendGuard(Rc::clone(send));
            selector.connect_selected_notify(move |selector| {
                if let Some(mode) = modes.get(selector.selected() as usize) {
                    send.send("effect", mode);
                }
            });
        }
        row.append(&selector);
        panel.append(&row);
    }

    if controls.torch {
        let torch = CheckButton::with_label("Torch (LED on)");
        torch.set_active(settings.get("torch").is_some_and(|value| value == "1"));
        {
            let send = SendGuard(Rc::clone(send));
            torch.connect_toggled(move |button| {
                send.send("torch", if button.is_active() { "1" } else { "0" });
            });
        }
        panel.append(&torch);
    }

    let reset = Button::with_label("Reset to auto");
    reset.set_tooltip_text(Some(
        "Restore auto exposure, autofocus, auto white balance, and no zoom",
    ));
    {
        let send = SendGuard(Rc::clone(send));
        reset.connect_clicked(move |_| send.send("reset", ""));
    }
    panel.append(&reset);
}

/// Wrapper so control callbacks can be `Fn` while capturing the sender.
#[derive(Clone)]
struct SendGuard(ControlSender);

impl SendGuard {
    fn send(&self, key: &str, value: &str) {
        (self.0)(key, value);
    }
}

fn available_camera_fps(modes: &[CameraMode], format: Option<&str>) -> Vec<u32> {
    let mut fps = modes
        .iter()
        .filter(|mode| Some(mode.format.as_str()) == format)
        .map(|mode| mode.fps)
        .collect::<Vec<_>>();
    fps.sort_unstable();
    fps.dedup();
    fps
}

fn filtered_camera_modes(
    modes: &[CameraMode],
    format: Option<&str>,
    fps_index: usize,
) -> Vec<CameraMode> {
    let fps = available_camera_fps(modes, format).get(fps_index).copied();
    modes
        .iter()
        .filter(|mode| Some(mode.format.as_str()) == format && Some(mode.fps) == fps)
        .cloned()
        .collect()
}

fn refresh_fps_selector(
    model: &StringList,
    selector: &DropDown,
    modes: &[CameraMode],
    format: Option<&str>,
    preferred_mode: Option<&CameraMode>,
) {
    let fps = available_camera_fps(modes, format);
    let labels = fps.iter().map(u32::to_string).collect::<Vec<_>>();
    let refs = labels.iter().map(String::as_str).collect::<Vec<_>>();
    model.splice(0, model.n_items(), &refs);
    selector.set_selected(
        preferred_mode
            .filter(|mode| Some(mode.format.as_str()) == format)
            .and_then(|mode| fps.iter().position(|fps| *fps == mode.fps))
            .unwrap_or(0) as u32,
    );
}

#[derive(Clone)]
enum AutomaticControl {
    Boolean(CheckButton),
    Menu(DropDown, Vec<i64>, Vec<i64>),
}

struct NumericControlConfig {
    path: String,
    id: String,
    minimum: i64,
    maximum: i64,
    step: i64,
}

fn connect_automatic_dependency(
    automatic: &AutomaticControl,
    slider: &Scale,
    reset: Option<&Button>,
    read_only: bool,
    config: &NumericControlConfig,
) {
    let update_slider: Rc<dyn Fn(bool, bool)> = Rc::new({
        let slider = slider.clone();
        let reset = reset.cloned();
        let config = NumericControlConfig {
            path: config.path.clone(),
            id: config.id.clone(),
            minimum: config.minimum,
            maximum: config.maximum,
            step: config.step,
        };
        move |is_manual: bool, apply_value: bool| {
            let enabled = !read_only && is_manual;
            slider.set_sensitive(enabled);
            if let Some(reset) = &reset {
                reset.set_sensitive(enabled);
            }
            if enabled && apply_value {
                let slider_value = quantize_control_value(
                    slider.value(),
                    config.minimum,
                    config.maximum,
                    config.step,
                );
                let value = if is_exposure_time_control(&config.id) {
                    v4l2::probe_controls(&config.path)
                        .into_iter()
                        .find(|control| control.id == config.id)
                        .map(|control| control.value)
                        .map(|value| {
                            quantize_control_value(
                                value as f64,
                                config.minimum,
                                config.maximum,
                                config.step,
                            )
                        })
                        .unwrap_or_else(|| {
                            log::warn!(
                                "Could not refresh V4L2 exposure control '{}' on '{}'; using the displayed value",
                                config.id,
                                config.path
                            );
                            slider_value
                        })
                } else {
                    slider_value
                };
                if slider.value() == value as f64 {
                    if let Err(error) = v4l2::set_control(&config.path, &config.id, value) {
                        log::warn!("Could not apply V4L2 control '{}': {error}", config.id);
                    }
                } else {
                    slider.set_value(value as f64);
                }
            }
        }
    });
    match automatic {
        AutomaticControl::Boolean(button) => {
            update_slider(!button.is_active(), false);
            let update_slider = update_slider.clone();
            button.connect_toggled(move |button| {
                update_slider(!button.is_active(), !button.is_active())
            });
        }
        AutomaticControl::Menu(selector, values, manual_values) => {
            let update = {
                let values = values.clone();
                let manual_values = manual_values.clone();
                let selector = selector.clone();
                let update_slider = update_slider.clone();
                move || {
                    let is_manual = values
                        .get(selector.selected() as usize)
                        .is_some_and(|value| manual_values.contains(value));
                    update_slider(is_manual, is_manual);
                }
            };
            update();
            selector.connect_selected_notify(move |_| update());
        }
    }
}

fn is_exposure_auto_control(id: &str) -> bool {
    matches!(id, "exposure_auto" | "auto_exposure")
}

fn is_focus_auto_control(id: &str) -> bool {
    matches!(
        id,
        "focus_auto" | "autofocus" | "focus_automatic_continuous"
    )
}

fn is_exposure_time_control(id: &str) -> bool {
    matches!(id, "exposure_absolute" | "exposure_time_absolute")
}

fn manual_exposure_values(menu: &[(i64, String)]) -> Vec<i64> {
    let named_manual = menu
        .iter()
        .filter(|(_, label)| label.to_ascii_lowercase().contains("manual"))
        .map(|(value, _)| *value)
        .collect::<Vec<_>>();
    if !named_manual.is_empty() {
        named_manual
    } else {
        menu.iter()
            .filter(|(value, _)| is_manual_exposure(*value))
            .map(|(value, _)| *value)
            .collect()
    }
}

fn is_manual_exposure(value: i64) -> bool {
    value == 1
}

fn reset_button() -> Button {
    let button = Button::from_icon_name("edit-undo-symbolic");
    button.set_tooltip_text(Some("Reset this control to its device default"));
    button
}

fn quantize_control_value(value: f64, minimum: i64, maximum: i64, step: i64) -> i64 {
    let step = step.max(1);
    let value = (value.round() as i64).clamp(minimum, maximum);
    minimum + ((value - minimum) / step) * step
}

fn has_adjustable_range(minimum: i64, maximum: i64) -> bool {
    minimum < maximum
}

#[cfg(test)]
mod tests {
    use super::{
        available_camera_fps, filtered_camera_modes, format_shutter_speed, has_adjustable_range,
        is_exposure_auto_control, is_exposure_time_control, is_focus_auto_control,
        is_manual_exposure, manual_exposure_values, quantize_control_value, shutter_speeds,
    };
    use crate::sources::v4l2::CameraMode;

    #[test]
    fn camera_modes_filter_by_format_and_available_fps() {
        let modes = vec![
            CameraMode {
                width: 640,
                height: 480,
                fps: 30,
                format: "YUYV".into(),
            },
            CameraMode {
                width: 1280,
                height: 720,
                fps: 30,
                format: "YUYV".into(),
            },
            CameraMode {
                width: 640,
                height: 480,
                fps: 15,
                format: "YUYV".into(),
            },
            CameraMode {
                width: 1920,
                height: 1080,
                fps: 30,
                format: "MJPG".into(),
            },
        ];

        assert_eq!(available_camera_fps(&modes, Some("YUYV")), [15, 30]);
        assert_eq!(
            filtered_camera_modes(&modes, Some("YUYV"), 0)
                .iter()
                .map(|mode| (mode.width, mode.height))
                .collect::<Vec<_>>(),
            [(640, 480)]
        );
        assert_eq!(
            filtered_camera_modes(&modes, Some("MJPG"), 0)
                .iter()
                .map(|mode| (mode.width, mode.height))
                .collect::<Vec<_>>(),
            [(1920, 1080)]
        );
    }

    #[test]
    fn exposure_slider_is_enabled_only_for_manual_exposure_mode() {
        assert!(!is_manual_exposure(0));
        assert!(is_manual_exposure(1));
        assert!(!is_manual_exposure(2));
        assert!(!is_manual_exposure(3));
    }

    #[test]
    fn shutter_speed_choices_are_conventional_and_within_sensor_range() {
        let speeds = shutter_speeds(10_000_000, 100_000_000);
        assert!(speeds.contains(&20_000_000));
        assert!(
            speeds
                .iter()
                .all(|speed| (10_000_000..=100_000_000).contains(speed))
        );
        assert_eq!(format_shutter_speed(20_000_000), "1/50");
        assert_eq!(format_shutter_speed(1_000_000_000), "1s");
    }

    #[test]
    fn exposure_auto_controls_use_manual_menu_entry() {
        let menu = vec![
            (0, "Auto".to_string()),
            (1, "Manual".to_string()),
            (2, "Shutter Priority".to_string()),
        ];

        assert!(is_exposure_auto_control("exposure_auto"));
        assert!(is_exposure_auto_control("auto_exposure"));
        assert!(is_exposure_time_control("exposure_absolute"));
        assert!(is_exposure_time_control("exposure_time_absolute"));
        assert!(!is_exposure_time_control("white_balance_temperature"));
        assert!(is_focus_auto_control("focus_automatic_continuous"));
        assert!(!is_focus_auto_control("focus_absolute"));
        assert_eq!(manual_exposure_values(&menu), [1]);
        assert_eq!(
            manual_exposure_values(&[(0, "Auto".into()), (1, "Mode 1".into())]),
            [1]
        );
    }

    #[test]
    fn control_reset_values_are_clamped_and_quantized() {
        assert_eq!(quantize_control_value(14.0, 0, 100, 8), 8);
        assert_eq!(quantize_control_value(105.0, 0, 100, 8), 96);
        assert_eq!(quantize_control_value(-5.0, 10, 100, 8), 10);
    }

    #[test]
    fn constant_controls_do_not_create_invalid_scale_ranges() {
        assert!(!has_adjustable_range(0, 0));
        assert!(!has_adjustable_range(5, 1));
        assert!(has_adjustable_range(0, 1));
    }
}
