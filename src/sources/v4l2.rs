use std::process::Command;

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CameraMode {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub format: String,
}

impl CameraMode {
    pub fn label(&self) -> String {
        format!(
            "{}×{} @ {} fps · {}",
            self.width, self.height, self.fps, self.format
        )
    }

    pub fn caps(&self) -> String {
        let media_type = match self.format.as_str() {
            "MJPG" => "image/jpeg",
            "YUYV" => "video/x-raw,format=YUY2",
            "YU12" => "video/x-raw,format=I420",
            other => return format!("video/x-raw,format={other}"),
        };
        format!(
            "{media_type},width={},height={},framerate={}/1",
            self.width, self.height, self.fps
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CameraControl {
    pub id: String,
    pub label: String,
    pub minimum: i64,
    pub maximum: i64,
    pub step: i64,
    pub value: i64,
    pub default: Option<i64>,
    pub kind: String,
    pub inactive: bool,
    pub read_only: bool,
    pub boolean: bool,
    pub menu: Vec<(i64, String)>,
}

pub fn probe_camera_modes(path: &str) -> Vec<CameraMode> {
    log::debug!("Probing V4L2 capture modes for '{path}'");
    let output = match Command::new("v4l2-ctl")
        .args(["-d", path, "--list-formats-ext"])
        .output()
    {
        Ok(output) if output.status.success() => output,
        Ok(output) => {
            log::warn!(
                "v4l2-ctl mode probe failed for '{path}' ({}): {}",
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            );
            return Vec::new();
        }
        Err(error) => {
            log::warn!("Could not run v4l2-ctl to probe '{path}' modes: {error}");
            return Vec::new();
        }
    };
    let modes = parse_camera_modes(&String::from_utf8_lossy(&output.stdout));
    log::debug!("Found {} mode(s) for '{path}'", modes.len());
    modes
}

pub fn parse_camera_modes(text: &str) -> Vec<CameraMode> {
    let mut modes = Vec::new();
    let mut format = String::new();
    let mut size = None;
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some((_, value)) = trimmed.split_once("'")
            && let Some((format_name, _)) = value.split_once('\'')
        {
            format = format_name.to_string();
        }
        if let Some(size_line) = trimmed.strip_prefix("Size: Discrete ") {
            size = parse_dimensions(size_line.split_whitespace().next().unwrap_or_default());
        } else if let Some(size_line) = trimmed.strip_prefix("Size: Stepwise ") {
            size = parse_dimensions(size_line.split_whitespace().next().unwrap_or_default());
        }
        if let Some(interval) = trimmed.strip_prefix("Interval: Discrete ")
            && let Some((width, height)) = size
            && let Some(fps) = interval
                .split('(')
                .nth(1)
                .and_then(|v| v.split('.').next())
                .and_then(|v| v.parse::<u32>().ok())
            && !format.is_empty()
        {
            let mode = CameraMode {
                width,
                height,
                fps,
                format: format.clone(),
            };
            if !modes.contains(&mode) {
                modes.push(mode);
            }
        }
    }
    modes.sort_by_key(|mode| (mode.width as u64 * mode.height as u64, mode.fps));
    modes
}

fn parse_dimensions(value: &str) -> Option<(u32, u32)> {
    let (width, height) = value.split_once('x')?;
    Some((width.parse().ok()?, height.parse().ok()?))
}

pub fn probe_controls(path: &str) -> Vec<CameraControl> {
    log::debug!("Probing V4L2 controls for '{path}'");
    let output = match Command::new("v4l2-ctl")
        .args(["-d", path, "--list-ctrls-menus"])
        .output()
    {
        Ok(output) if output.status.success() => output,
        Ok(output) => {
            log::warn!(
                "v4l2-ctl control probe failed for '{path}' ({}): {}",
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            );
            return Vec::new();
        }
        Err(error) => {
            log::warn!("Could not run v4l2-ctl to probe '{path}' controls: {error}");
            return Vec::new();
        }
    };
    let controls = parse_controls(&String::from_utf8_lossy(&output.stdout));
    log::debug!("Found {} control(s) for '{path}'", controls.len());
    controls
}

pub fn parse_controls(text: &str) -> Vec<CameraControl> {
    let mut controls: Vec<CameraControl> = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some((index, label)) = trimmed.split_once(": ")
            && let Some(index) = index.trim().parse::<i64>().ok()
            && let Some(control) = controls.last_mut()
            && !label.contains("0x")
            && (control.kind == "menu" || control.kind == "integer_menu")
        {
            control.menu.push((index, label.to_string()));
            continue;
        }
        if trimmed.is_empty()
            || trimmed.starts_with("User Controls")
            || trimmed.starts_with("Camera Controls")
            || trimmed.starts_with("Codec Controls")
            || trimmed.starts_with("JPEG Controls")
            || trimmed.starts_with("Image Source Controls")
            || trimmed.starts_with("Image Processing Controls")
        {
            continue;
        }
        let (name, kind, attributes) = if let Some((name, details)) = trimmed.split_once(" 0x") {
            let Some((typed, attributes)) = details.split_once(':') else {
                continue;
            };
            let Some(kind) = typed
                .split('(')
                .nth(1)
                .and_then(|part| part.split(')').next())
            else {
                continue;
            };
            (name.trim(), kind.trim(), attributes)
        } else if let Some(name) = trimmed.strip_suffix(" (button)") {
            (name.trim(), "button", "")
        } else {
            continue;
        };
        let field = |key: &str| -> Option<i64> {
            attributes
                .split_whitespace()
                .find_map(|item| item.strip_prefix(&format!("{key}="))?.parse().ok())
        };
        let boolean = kind == "bool";
        let minimum = field("min").unwrap_or(0);
        let maximum = field("max").unwrap_or(if boolean { 1 } else { minimum });
        controls.push(CameraControl {
            id: name.trim().to_string(),
            label: format!("{} · {kind}", name.trim().replace('_', " ")),
            minimum,
            maximum,
            step: field("step").unwrap_or(1).max(1),
            value: field("value").unwrap_or_else(|| field("default").unwrap_or(minimum)),
            default: field("default"),
            kind: kind.to_string(),
            inactive: attributes.contains("inactive"),
            read_only: attributes.contains("read-only")
                || attributes.contains("read_only")
                || kind == "button"
                || kind == "compound",
            boolean,
            menu: Vec::new(),
        });
    }
    controls
}

pub fn pipeline_description(path: &str, mode: Option<&CameraMode>) -> String {
    let source = format!(
        "v4l2src device=\"{}\"",
        path.replace('\\', "\\\\").replace('"', "\\\"")
    );
    let caps = mode
        .map(|mode| format!(" caps={}", mode.caps()))
        .unwrap_or_default();
    if mode.is_some_and(|mode| mode.format == "MJPG") {
        return format!(
            "{source} ! capsfilter name=camera_mode{caps} ! tee name=recording_tee recording_tee. ! queue ! decodebin ! videoconvert ! video/x-raw,format=RGBA ! tee name=capture_tee capture_tee. ! queue leaky=downstream max-size-buffers=1 ! appsink name=preview_sink max-buffers=1 drop=true sync=true"
        );
    }
    let decoder = if mode.is_none() { " ! decodebin" } else { "" };
    format!(
        "{source} ! capsfilter name=camera_mode{caps}{decoder} ! videoconvert ! video/x-raw,format=RGBA ! tee name=capture_tee capture_tee. ! queue leaky=downstream max-size-buffers=1 ! appsink name=preview_sink max-buffers=1 drop=true sync=true"
    )
}

pub fn set_control(path: &str, id: &str, value: i64) -> Result<(), String> {
    log::debug!("Setting V4L2 control {id}={value} on '{path}'");
    match Command::new("v4l2-ctl")
        .args(["-d", path, &format!("--set-ctrl={id}={value}")])
        .output()
    {
        Ok(output) if output.status.success() => {
            log::debug!("V4L2 control {id} updated successfully");
            Ok(())
        }
        Ok(output) => {
            let error = format!(
                "v4l2-ctl failed setting {id}={value} on '{path}' ({}): {}",
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            );
            log::error!("{error}");
            Err(error)
        }
        Err(error) => {
            let error = format!("Could not run v4l2-ctl for '{path}' control {id}: {error}");
            log::error!("{error}");
            Err(error)
        }
    }
}
