pub mod controls;
pub mod droidcam;
pub mod gstreamer;
pub mod jack;
pub mod scrcpy;
pub mod v4l2;

#[derive(Clone)]
pub enum SourceKind {
    Camera {
        path: String,
        name: String,
        modes: Vec<v4l2::CameraMode>,
        controls: Vec<v4l2::CameraControl>,
    },
    PhoneCamera {
        serial: String,
        name: String,
        cameras: Vec<scrcpy::PhoneCamera>,
    },
    PhoneDisplay {
        serial: String,
        name: String,
    },
    DroidCam {
        name: String,
    },
    Screen,
    JackAudio,
}

impl SourceKind {
    pub fn label(&self) -> String {
        match self {
            Self::Camera { name, .. }
            | Self::PhoneCamera { name, .. }
            | Self::PhoneDisplay { name, .. }
            | Self::DroidCam { name } => name.clone(),
            Self::Screen => "Screen capture (X11)".into(),
            Self::JackAudio => "JACK audio input".into(),
        }
    }

    pub fn key(&self) -> String {
        match self {
            Self::Camera { path, .. } => format!("camera:{path}"),
            Self::PhoneCamera { serial, .. } => format!("phone-camera:{serial}"),
            Self::PhoneDisplay { serial, .. } => format!("phone-display:{serial}"),
            Self::DroidCam { name } => format!("droidcam:{name}"),
            Self::Screen => "screen".into(),
            Self::JackAudio => "jack-audio".into(),
        }
    }
}

pub fn discover_sources() -> Vec<SourceKind> {
    let mut sources = gstreamer::discover_cameras();
    sources.push(SourceKind::Screen);
    sources.push(SourceKind::JackAudio);
    sources.extend(scrcpy::discover_sources());
    log::info!(
        "Source discovery completed with {} source(s)",
        sources.len()
    );
    sources
}
