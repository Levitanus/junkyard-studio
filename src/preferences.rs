use std::{collections::BTreeMap, fs, path::PathBuf};

fn preferences_path() -> PathBuf {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))
        .unwrap_or_else(|| PathBuf::from("."))
        .join("video-recorder")
        .join("preferences.json")
}

fn read() -> BTreeMap<String, PathBuf> {
    read_from(&preferences_path())
}

fn read_from(path: &std::path::Path) -> BTreeMap<String, PathBuf> {
    fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

pub fn last_directory(key: &str) -> Option<PathBuf> {
    let path = read().remove(key)?;
    if path.is_dir() {
        Some(path)
    } else {
        path.parent()
            .filter(|parent| parent.is_dir())
            .map(PathBuf::from)
    }
}

pub fn remember_directory(key: &str, path: PathBuf) {
    let directory = if path.is_dir() {
        path
    } else {
        let Some(parent) = path.parent() else {
            return;
        };
        parent.to_path_buf()
    };
    let file = preferences_path();
    let mut preferences = read();
    preferences.insert(key.to_string(), directory);
    if let Some(parent) = file.parent()
        && let Err(error) = fs::create_dir_all(parent)
    {
        log::warn!(
            "Could not create preferences directory '{}': {error}",
            parent.display()
        );
        return;
    }
    match serde_json::to_vec_pretty(&preferences) {
        Ok(contents) => {
            if let Err(error) = fs::write(&file, contents) {
                log::warn!("Could not save preferences '{}': {error}", file.display());
            }
        }
        Err(error) => log::warn!("Could not serialize preferences: {error}"),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn directory_preference_uses_each_dialog_key_independently() {
        let config =
            std::env::temp_dir().join(format!("video-recorder-prefs-{}", std::process::id()));
        let folder = config.join("folder");
        std::fs::create_dir_all(&folder).unwrap();
        let preference = config.join("preferences.json");
        std::fs::write(&preference, "{}").unwrap();

        let mut values = std::collections::BTreeMap::new();
        values.insert("session-load".to_string(), folder.clone());
        std::fs::write(&preference, serde_json::to_vec(&values).unwrap()).unwrap();
        assert_eq!(
            super::read_from(&preference).get("session-load"),
            Some(&folder)
        );
        assert!(!super::read_from(&preference).contains_key("session-save"));

        let _ = std::fs::remove_dir_all(config);
    }
}
