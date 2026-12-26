pub mod controls;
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
    PhoneCameraApp {
        serial: String,
        name: String,
    },
    PhoneDisplay {
        serial: String,
        name: String,
    },
    Screen,
    JackAudio {
        input: u8,
        channels: u32,
    },
}

impl SourceKind {
    pub fn label(&self) -> String {
        match self {
            Self::Camera { name, .. }
            | Self::PhoneCameraApp { name, .. }
            | Self::PhoneDisplay { name, .. } => name.clone(),
            Self::Screen => "Screen capture (X11)".into(),
            Self::JackAudio { input, .. } => format!("JACK audio input {input}"),
        }
    }

    pub fn key(&self) -> String {
        match self {
            Self::Camera { name, .. } => format!("v4l2:{name}"),
            Self::PhoneCameraApp { serial, .. } => format!("android_camera_app:{serial}"),
            Self::PhoneDisplay { serial, .. } => format!("android_display:{serial}"),
            Self::Screen => "screen:x11".into(),
            Self::JackAudio { input, .. } => format!("jack_audio:input_{input}"),
        }
    }

    pub fn session_identity(&self) -> Option<(&'static str, &str)> {
        match self {
            Self::Camera { name, .. } => Some(("v4l2", name)),
            Self::PhoneCameraApp { serial, .. } => Some(("android_camera_app", serial)),
            Self::PhoneDisplay { serial, .. } => Some(("android_display", serial)),
            Self::Screen => Some(("screen", "x11")),
            Self::JackAudio { input, .. } => Some((
                "jack_audio",
                match input {
                    1 => "input_1",
                    2 => "input_2",
                    3 => "input_3",
                    _ => "input_1",
                },
            )),
        }
    }
}

pub fn discover_sources() -> Vec<SourceKind> {
    let mut sources = gstreamer::discover_cameras();
    sources.push(SourceKind::Screen);
    sources.extend((1..=3).map(|input| SourceKind::JackAudio { input, channels: 2 }));
    sources.extend(scrcpy::discover_sources());
    log::info!(
        "Source discovery completed with {} source(s)",
        sources.len()
    );
    sources
}

#[cfg(test)]
mod tests {
    use super::SourceKind;

    #[test]
    fn jack_sources_have_distinct_keys_and_stereo_defaults() {
        let sources = (1..=3)
            .map(|input| SourceKind::JackAudio { input, channels: 2 })
            .collect::<Vec<_>>();
        assert_eq!(
            sources.iter().map(SourceKind::key).collect::<Vec<_>>(),
            [
                "jack_audio:input_1",
                "jack_audio:input_2",
                "jack_audio:input_3",
            ]
        );
        assert!(
            sources
                .iter()
                .all(|source| matches!(source, SourceKind::JackAudio { channels: 2, .. }))
        );
    }
}
