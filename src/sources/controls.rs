use std::cell::RefCell;
use std::rc::Rc;

use gtk4::{
    Box as GtkBox, Button, CheckButton, DropDown, Label, Orientation, Scale, StringList, prelude::*,
};

use crate::sources::{
    SourceKind,
    v4l2::{self, CameraMode},
};

pub fn build_source_controls(
    panel: &GtkBox,
    source: &SourceKind,
    active_mode: Option<&CameraMode>,
    on_mode_changed: impl Fn(&CameraMode) + 'static,
) {
    while let Some(child) = panel.first_child() {
        panel.remove(&child);
    }
    match source {
        SourceKind::DroidCam { .. } => {
            let title = Label::new(Some("DroidCam"));
            title.add_css_class("heading");
            title.set_halign(gtk4::Align::Start);
            panel.append(&title);
            panel.append(&Label::new(Some(
                "Direct JPEG stream over ADB. Adjust camera settings in the DroidCam phone app.",
            )));
        }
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
                    widget.connect_toggled(move |widget| {
                        let value = i32::from(widget.is_active());
                        log::debug!("Toggled V4L2 boolean control '{control_name}' to {value}");
                        v4l2::set_control(&control_path, &id, value.into());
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
                                v4l2::set_control(&path, &control_id, i64::from(default));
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
                    widget.connect_selected_notify(move |widget| {
                        if let Some(value) = values.get(widget.selected() as usize) {
                            log::debug!("Changed V4L2 menu control '{control_id}' to {value}");
                            v4l2::set_control(&control_path, &control_id, *value);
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
                                    v4l2::set_control(&path, &control_id, default);
                                } else {
                                    reset_widget.set_selected(index as u32);
                                }
                            } else {
                                v4l2::set_control(&path, &control_id, default);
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
                    widget.connect_value_changed(move |widget| {
                        let value = quantize_control_value(widget.value(), minimum, maximum, step);
                        log::debug!("Changed V4L2 numeric control '{control_id}' to {value}");
                        v4l2::set_control(&control_path, &control_id, value);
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
                                v4l2::set_control(&path, &control_id, default);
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
        SourceKind::PhoneCamera { cameras, .. } => {
            let ids = cameras
                .iter()
                .map(|camera| format!("{} · {} {}", camera.id, camera.facing, camera.sensor_size))
                .collect::<Vec<_>>();
            if !ids.is_empty() {
                let refs = ids.iter().map(String::as_str).collect::<Vec<_>>();
                panel.append(&DropDown::new(
                    Some(StringList::new(&refs)),
                    None::<gtk4::Expression>,
                ));
            }
            if let Some(camera) = cameras.first() {
                let sizes = camera.sizes.iter().map(String::as_str).collect::<Vec<_>>();
                if !sizes.is_empty() {
                    panel.append(&DropDown::new(
                        Some(StringList::new(&sizes)),
                        None::<gtk4::Expression>,
                    ));
                }
                let rates = camera.fps.iter().map(u32::to_string).collect::<Vec<_>>();
                let refs = rates.iter().map(String::as_str).collect::<Vec<_>>();
                if !refs.is_empty() {
                    panel.append(&DropDown::new(
                        Some(StringList::new(&refs)),
                        None::<gtk4::Expression>,
                    ));
                }
                let zoom = gtk4::Scale::with_range(
                    Orientation::Horizontal,
                    camera.min_zoom,
                    camera.max_zoom.max(camera.min_zoom + 0.1),
                    0.1,
                );
                zoom.set_value(camera.min_zoom);
                panel.append(&zoom);
            }
            panel.append(&Label::new(Some(
                "scrcpy does not expose ISO, shutter or manual WB. For those, use the direct DroidCam stream and adjust settings in its phone app.",
            )));
        }
        SourceKind::PhoneCameraApp { .. } => {
            let title = Label::new(Some("Local Android camera app"));
            title.add_css_class("heading");
            title.set_halign(gtk4::Align::Start);
            panel.append(&title);
            panel.append(&Label::new(Some(
                "Uses Camera2 and the phone's H.264 encoder, up to 1080p30. The companion app will open on the phone and may ask for camera permission.",
            )));
        }
        SourceKind::PhoneDisplay { .. } => panel.append(&Label::new(Some(
            "scrcpy display mirroring; this source does not expose phone camera controls.",
        ))),
        SourceKind::Screen => panel.append(&Label::new(Some("X11 desktop capture (no PipeWire)."))),
        SourceKind::JackAudio => panel.append(&Label::new(Some(
            "JACK input meter; route producer outputs into VideoRecorder's JACK input ports.",
        ))),
    }
    panel.set_visible(true);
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
                    v4l2::set_control(&config.path, &config.id, value);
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
        available_camera_fps, filtered_camera_modes, has_adjustable_range,
        is_exposure_auto_control, is_exposure_time_control, is_focus_auto_control,
        is_manual_exposure, manual_exposure_values, quantize_control_value,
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
