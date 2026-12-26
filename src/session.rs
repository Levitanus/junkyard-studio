use std::{collections::BTreeMap, fs, path::Path};

use serde::{Deserialize, Serialize};

use crate::sources::{SourceKind, v4l2::CameraMode};

const CURRENT_VERSION: u32 = 1;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SavedSource {
    pub source_type: String,
    pub identifier: String,
    pub label: String,
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub camera_mode: Option<CameraMode>,
    #[serde(default)]
    pub controls: BTreeMap<String, i64>,
    #[serde(default)]
    pub phone_controls: BTreeMap<String, String>,
    #[serde(default)]
    pub offset_ms: i64,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

impl SavedSource {
    pub fn from_source(source: &SourceKind) -> Option<Self> {
        let (source_type, identifier) = source.session_identity()?;
        let controls = match source {
            SourceKind::Camera { controls, .. } => controls
                .iter()
                .map(|control| (control.id.clone(), control.value))
                .collect(),
            _ => BTreeMap::new(),
        };
        Some(Self {
            source_type: source_type.into(),
            identifier: identifier.into(),
            label: source.label(),
            enabled: true,
            camera_mode: None,
            controls,
            phone_controls: BTreeMap::new(),
            offset_ms: 0,
            extra: match source {
                SourceKind::JackAudio { channels, .. } => {
                    BTreeMap::from([("jack_channels".into(), serde_json::Value::from(*channels))])
                }
                _ => BTreeMap::new(),
            },
        })
    }

    pub fn key(&self) -> String {
        format!("{}:{}", self.source_type, self.identifier)
    }

    pub fn matches(&self, source: &SourceKind) -> bool {
        source.session_identity().is_some_and(|(source_type, id)| {
            self.source_type == source_type
                && (self.identifier == id
                    || (self.source_type == "jack_audio"
                        && self.identifier == "default"
                        && id == "input_1"))
        })
    }

    pub fn configure_source(&self, source: &mut SourceKind) {
        if let SourceKind::JackAudio { channels, .. } = source {
            *channels = self
                .extra
                .get("jack_channels")
                .and_then(serde_json::Value::as_u64)
                .filter(|channels| matches!(channels, 1 | 2))
                .unwrap_or(2) as u32;
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SessionFile {
    #[serde(default = "current_version")]
    pub version: u32,
    #[serde(default)]
    pub sources: Vec<SavedSource>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

impl SessionFile {
    pub fn new(sources: Vec<SavedSource>) -> Self {
        Self {
            version: CURRENT_VERSION,
            sources,
            extra: BTreeMap::new(),
        }
    }

    pub fn read(path: &Path) -> Result<Self, String> {
        let text = fs::read_to_string(path)
            .map_err(|error| format!("Could not read session '{}': {error}", path.display()))?;
        serde_json::from_str(&text)
            .map_err(|error| format!("Could not parse session '{}': {error}", path.display()))
    }

    pub fn write(&self, path: &Path) -> Result<(), String> {
        let text = serde_json::to_string_pretty(self)
            .map_err(|error| format!("Could not serialize session: {error}"))?;
        fs::write(path, text)
            .map_err(|error| format!("Could not write session '{}': {error}", path.display()))
    }
}

fn current_version() -> u32 {
    CURRENT_VERSION
}

pub fn effective_offset_ms(offset_ms: i64, minimum_offset_ms: i64) -> i64 {
    offset_ms.saturating_sub(minimum_offset_ms).max(0)
}

#[cfg(test)]
mod tests {
    use super::{SavedSource, SessionFile};
    use crate::sources::SourceKind;
    use std::collections::BTreeMap;

    #[test]
    fn session_source_identity_uses_camera_name_and_android_serial() {
        let camera = SourceKind::Camera {
            path: "/dev/video8".into(),
            name: "USB Camera".into(),
            modes: Vec::new(),
            controls: Vec::new(),
        };
        let phone = SourceKind::PhoneDisplay {
            serial: "adb-device-123".into(),
            name: "Phone display".into(),
        };
        let local_camera = SourceKind::PhoneCameraApp {
            serial: "adb-device-123".into(),
            name: "Phone local camera".into(),
        };

        assert_eq!(
            SavedSource::from_source(&camera).map(|saved| (
                saved.source_type.clone(),
                saved.identifier.clone(),
                saved.matches(&camera)
            )),
            Some(("v4l2".into(), "USB Camera".into(), true))
        );
        assert_eq!(
            SavedSource::from_source(&camera).map(|saved| saved.key()),
            Some(camera.key())
        );
        assert_eq!(
            SavedSource::from_source(&phone).map(|saved| (saved.source_type, saved.identifier)),
            Some(("android_display".into(), "adb-device-123".into()))
        );
        let saved_camera =
            SavedSource::from_source(&local_camera).expect("local phone camera is saveable");
        assert_eq!(saved_camera.key(), local_camera.key());
        assert!(saved_camera.matches(&local_camera));
    }

    #[test]
    fn session_schema_ignores_unknown_fields_and_source_types() {
        let session: SessionFile = serde_json::from_str(
            r#"{"version":2,"future_metadata":{"x":1},"sources":[{"source_type":"future_camera","identifier":"id","label":"Future","enabled":false,"future_setting":7}]}"#,
        )
        .expect("forward-compatible session should parse");

        assert_eq!(session.version, 2);
        assert_eq!(session.sources[0].source_type, "future_camera");
        let output = serde_json::to_value(session).expect("session should serialize");
        assert_eq!(output["future_metadata"]["x"], 1);
        assert_eq!(output["sources"][0]["future_setting"], 7);
    }

    #[test]
    fn source_offsets_default_and_round_trip_as_signed_milliseconds() {
        let mut session: SessionFile = serde_json::from_str(
            r#"{"sources":[{"source_type":"v4l2","identifier":"cam","label":"Camera"}]}"#,
        )
        .expect("old session should load");
        assert_eq!(session.sources[0].offset_ms, 0);
        session.sources[0].offset_ms = -125;
        let output = serde_json::to_value(session).expect("session should serialize");
        assert_eq!(output["sources"][0]["offset_ms"], -125);
    }

    #[test]
    fn phone_camera_settings_round_trip_with_legacy_sessions() {
        let mut session: SessionFile = serde_json::from_str(
            r#"{"sources":[{"source_type":"android_camera_app","identifier":"phone","label":"Phone"}]}"#,
        )
        .expect("legacy session should load without phone controls");
        assert!(session.sources[0].phone_controls.is_empty());
        session.sources[0]
            .phone_controls
            .insert("iso".into(), "400".into());
        let output = serde_json::to_value(session).expect("session should serialize");
        assert_eq!(output["sources"][0]["phone_controls"]["iso"], "400");
    }

    #[test]
    fn jack_channel_count_is_saved_and_defaults_to_stereo_for_legacy_sessions() {
        let mut saved = SavedSource {
            source_type: "jack_audio".into(),
            identifier: "input_2".into(),
            label: "JACK audio input 2".into(),
            enabled: true,
            camera_mode: None,
            controls: Default::default(),
            phone_controls: Default::default(),
            offset_ms: 0,
            extra: BTreeMap::new(),
        };
        let mut legacy_source = SourceKind::JackAudio {
            input: 2,
            channels: 1,
        };
        saved.configure_source(&mut legacy_source);
        assert!(matches!(
            legacy_source,
            SourceKind::JackAudio { channels: 2, .. }
        ));
        saved.extra.insert("jack_channels".into(), 1.into());
        let mut mono_source = SourceKind::JackAudio {
            input: 2,
            channels: 2,
        };
        saved.configure_source(&mut mono_source);
        assert!(matches!(
            mono_source,
            SourceKind::JackAudio { channels: 1, .. }
        ));
        let old_default = SavedSource {
            identifier: "default".into(),
            ..saved
        };
        assert!(old_default.matches(&SourceKind::JackAudio {
            input: 1,
            channels: 2,
        }));
    }

    #[test]
    fn normalized_offsets_preserve_relative_delays_and_have_zero_origin() {
        let configured = [-250_i64, 0, 125];
        let minimum = *configured.iter().min().expect("at least one source");
        let effective = configured.map(|offset| super::effective_offset_ms(offset, minimum));

        assert_eq!(effective, [0, 250, 375]);
        assert_eq!(effective[1] - effective[0], configured[1] - configured[0]);
        assert_eq!(effective[2] - effective[1], configured[2] - configured[1]);
    }
}
