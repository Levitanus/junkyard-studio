pub mod controls;
pub mod droidcam;
pub mod gstreamer;
pub mod jack;
pub mod phonecam;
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
    PhoneCameraApp {
        serial: String,
        name: String,
    },
    PhoneDisplay {
        serial: String,
        name: String,
    },
    DroidCam {
        serial: String,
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
            | Self::PhoneCameraApp { name, .. }
            | Self::PhoneDisplay { name, .. }
            | Self::DroidCam { name, .. } => name.clone(),
            Self::Screen => "Screen capture (X11)".into(),
            Self::JackAudio => "JACK audio input".into(),
        }
    }

    pub fn key(&self) -> String {
        match self {
            Self::Camera { name, .. } => format!("v4l2:{name}"),
            Self::PhoneCamera { serial, .. } => format!("android_camera:{serial}"),
            Self::PhoneCameraApp { serial, .. } => format!("android_camera_app:{serial}"),
            Self::PhoneDisplay { serial, .. } => format!("android_display:{serial}"),
            Self::DroidCam { serial, .. } => format!("android_droidcam:{serial}"),
            Self::Screen => "screen:x11".into(),
            Self::JackAudio => "jack_audio:default".into(),
        }
    }

    pub fn session_identity(&self) -> Option<(&'static str, &str)> {
        match self {
            Self::Camera { name, .. } => Some(("v4l2", name)),
            Self::PhoneCamera { serial, .. } => Some(("android_camera", serial)),
            Self::PhoneCameraApp { serial, .. } => Some(("android_camera_app", serial)),
            Self::PhoneDisplay { serial, .. } => Some(("android_display", serial)),
            Self::DroidCam { serial, .. } => Some(("android_droidcam", serial)),
            Self::Screen => Some(("screen", "x11")),
            Self::JackAudio => Some(("jack_audio", "default")),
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
