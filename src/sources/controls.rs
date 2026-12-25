use gtk4::{Box as GtkBox, CheckButton, DropDown, Label, Orientation, StringList, prelude::*};

use crate::sources::{
    SourceKind,
    v4l2::{self, CameraMode},
};

pub fn build_source_controls(panel: &GtkBox, source: &SourceKind) {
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
                let formats = modes
                    .iter()
                    .map(|mode| mode.format.clone())
                    .fold(Vec::<String>::new(), |mut formats, format| {
                        if !formats.contains(&format) {
                            formats.push(format);
                        }
                        formats
                    });
                let format_refs = formats.iter().map(String::as_str).collect::<Vec<_>>();
                let format_selector =
                    DropDown::new(Some(StringList::new(&format_refs)), None::<gtk4::Expression>);
                let resolution_model = StringList::new(&[]);
                let resolution_selector = DropDown::new(
                    Some(resolution_model.clone()),
                    None::<gtk4::Expression>,
                );
                let mode_row = GtkBox::new(Orientation::Horizontal, 8);
                mode_row.append(&Label::new(Some("Stream mode")));
                mode_row.append(&format_selector);
                mode_row.append(&Label::new(Some("Resolution")));
                mode_row.append(&resolution_selector);
                panel.append(&mode_row);
                format_selector.set_tooltip_text(Some(
                    "Choose a pixel format to filter the available resolutions.",
                ));
                resolution_selector.set_tooltip_text(Some(
                    "Preview settings are a UI mockup and do not restart the active capture.",
                ));

                let populate_resolutions = {
                    let resolution_model = resolution_model.clone();
                    let modes = modes.clone();
                    move |format_index: u32| {
                        let selected_format = formats.get(format_index as usize);
                        let labels = modes
                            .iter()
                            .filter(|mode| Some(&mode.format) == selected_format)
                            .map(CameraMode::label)
                            .collect::<Vec<_>>();
                        let refs = labels.iter().map(String::as_str).collect::<Vec<_>>();
                        resolution_model.splice(0, resolution_model.n_items(), &refs);
                        resolution_selector.set_selected(0);
                        log::debug!(
                            "Filtered {} resolution mode(s) for camera format {:?}",
                            labels.len(),
                            selected_format
                        );
                    }
                };
                populate_resolutions(format_selector.selected());
                format_selector.connect_selected_notify(move |selector| {
                    populate_resolutions(selector.selected());
                });
            }

            let mut autofocus = None;
            let mut focus_slider = None;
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
                    widget.connect_toggled(move |widget| {
                        let value = i32::from(widget.is_active());
                        log::debug!("Toggled V4L2 boolean control '{control_name}' to {value}");
                        v4l2::set_control(&path, &id, value.into());
                    });
                    if matches!(control.id.as_str(), "focus_auto" | "autofocus") {
                        autofocus = Some(widget.clone());
                    }
                    row.append(&widget);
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
                    let values = control.menu.iter().map(|(value, _)| *value).collect::<Vec<_>>();
                    let control_id = id.clone();
                    widget.connect_selected_notify(move |widget| {
                        if let Some(value) = values.get(widget.selected() as usize) {
                            log::debug!(
                                "Changed V4L2 menu control '{control_id}' to {value}"
                            );
                            v4l2::set_control(&path, &control_id, *value);
                        }
                    });
                    row.append(&widget);
                } else {
                    let widget = gtk4::Scale::with_range(
                        Orientation::Horizontal,
                        control.minimum as f64,
                        control.maximum as f64,
                        control.step.max(1) as f64,
                    );
                    widget.set_hexpand(true);
                    widget.set_draw_value(true);
                    widget.set_digits(0);
                    widget.set_value(
                        control
                            .value
                            .clamp(control.minimum, control.maximum) as f64,
                    );
                    widget.set_sensitive(!control.inactive && !control.read_only);
                    let low = control.minimum;
                    let high = control.maximum;
                    let step = control.step.max(1);
                    let control_id = id.clone();
                    widget.connect_value_changed(move |widget| {
                        let value = (widget.value().round() as i64).clamp(low, high);
                        let value = low + ((value - low) / step) * step;
                        log::debug!("Changed V4L2 numeric control '{control_id}' to {value}");
                        v4l2::set_control(&path, &control_id, value);
                    });
                    if matches!(control.id.as_str(), "focus_absolute" | "focus_position") {
                        focus_slider = Some(widget.clone());
                    }
                    row.append(&widget);
                }
                if control.inactive {
                    row.append(&Label::new(Some(
                        "inactive while related automatic mode is enabled",
                    )));
                }
                panel.append(&row);
            }
            if let (Some(autofocus), Some(focus_slider)) = (autofocus, focus_slider) {
                focus_slider.set_sensitive(!autofocus.is_active());
                autofocus.connect_toggled(move |autofocus| {
                    focus_slider.set_sensitive(!autofocus.is_active());
                });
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
                "scrcpy does not expose ISO, shutter or manual WB. For those, use DroidCam phone app + V4L2 virtual camera.",
            )));
        }
        SourceKind::DroidCam { name } => panel.append(&Label::new(Some(&format!(
            "{name}: activate the DroidCam OBS source/virtual camera first; phone-side manual controls are adjusted in the app."
        )))),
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
