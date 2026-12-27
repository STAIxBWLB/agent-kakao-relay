//! One roll-forward decision for all six room files. The private journal
//! contains the complete replacement bytes, never arbitrary destination paths.
use crate::{atomic_file::write_atomic_private, config::Config, rooms::RoomsFile, state};
use serde::{Deserialize, Serialize};
use std::{collections::HashMap, fs, path::Path, sync::RwLock};

pub(crate) static SNAPSHOT: RwLock<()> = RwLock::new(());
pub const BLOCK: &str = "Room rename committed but installation is incomplete. Collection and sending are stopped. Restore storage access and restart the relay to finish the rename. Do not edit config.yaml until the rename is complete.";
pub const EDIT_STEP: &str = "Move config.yaml aside to a private location and restart the relay. Recovery installs the missing config.yaml. Reapply your edits after the rename completes.";
pub const JOURNAL: &str = "room-rename.json";

pub fn pending(dir: &Path) -> bool {
    dir.join(JOURNAL).try_exists().unwrap_or(true)
}

pub(crate) fn move_key<T>(
    map: &mut HashMap<String, T>,
    old: &str,
    new: &str,
) -> Result<(), String> {
    if map.keys().any(|k| crate::rooms::nfc(k) == new) {
        return Err("The destination already has room state".into());
    }
    if let Some(value) = map.remove(old) {
        map.insert(new.to_owned(), value);
    }
    Ok(())
}

pub(crate) fn move_origin(
    map: &mut HashMap<String, String>,
    old: &str,
    new: &str,
) -> Result<(), String> {
    move_key(map, old, new)?;
    map.entry(new.to_owned()).or_insert_with(|| old.to_owned());
    Ok(())
}

pub(crate) fn read<T: serde::de::DeserializeOwned + Default>(path: &Path) -> Result<T, String> {
    match fs::read(path) {
        Ok(raw) => serde_json::from_slice(&raw).map_err(|e| format!("Invalid room state: {e}")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(T::default()),
        Err(e) => Err(e.to_string()),
    }
}

pub(crate) fn encode(value: &impl Serialize) -> Result<String, String> {
    serde_json::to_string_pretty(value).map_err(|e| e.to_string())
}

#[derive(Serialize, Deserialize)]
struct Journal {
    // Absent in legacy journals, which retain their original roll-forward behavior.
    original_config: Option<String>,
    config: String,
    registry: String,
    dedupe: String,
    files: String,
    last: String,
    failing: String,
}

impl Journal {
    fn read(dir: &Path) -> Result<Self, String> {
        let bytes = fs::read(dir.join(JOURNAL)).map_err(|e| e.to_string())?;
        serde_json::from_slice(&bytes).map_err(|e| e.to_string())
    }

    fn check_config(&self, path: &Path) -> Result<(), String> {
        let Some(original) = &self.original_config else {
            return Ok(());
        };
        match fs::read(path) {
            Ok(current) if current == self.config.as_bytes() || current == original.as_bytes() => {
                Ok(())
            }
            Ok(_) => Err(format!(
                "{} changed during a pending room rename. {EDIT_STEP}",
                path.display()
            )),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(format!("Cannot read {}: {e}", path.display())),
        }
    }

    fn install(&self, dir: &Path, config_path: &Path, limit: usize) -> Result<(), String> {
        let config: Config = serde_yaml::from_str(&self.config).map_err(|e| e.to_string())?;
        config.validate()?;
        self.check_config(config_path)?;
        let targets = [
            (dir.join("dedupe.json"), &self.dedupe),
            (dir.join("files.json"), &self.files),
            (state::LastRead::path(dir), &self.last),
            (state::RoomsFailing::path(dir), &self.failing),
            (config.sync_root().join("rooms/rooms.json"), &self.registry),
            (config_path.to_owned(), &self.config),
        ];
        for (i, (path, data)) in targets.into_iter().enumerate() {
            if i == limit {
                return Err("interrupted rename".into());
            }
            if path == config_path {
                self.check_config(config_path)?;
            }
            write_atomic_private(&path, data.as_bytes())?;
        }
        fs::remove_file(dir.join(JOURNAL)).map_err(|e| e.to_string())
    }
}

/// Only a confirmed edit warrants moving config.yaml aside. Do not install
/// anything or log the legacy-journal warning during a diagnostic.
pub fn pending_config_edited(dir: &Path, config_path: &Path) -> bool {
    Journal::read(dir).is_ok_and(|journal| {
        journal
            .check_config(config_path)
            .is_err_and(|error| error.ends_with(EDIT_STEP))
    })
}

pub fn recover_rename(dir: &Path, config_path: &Path) -> Result<(), String> {
    if !pending(dir) {
        return Ok(());
    }
    let _lock = state::collection_lock(dir)?;
    // Another relay could have finished recovery before we took the lock.
    if !pending(dir) {
        return Ok(());
    }
    let journal = Journal::read(dir)?;
    if journal.original_config.is_none() {
        state::log_line(dir, "Recovering a legacy room rename. The journal replaces config.yaml without checking for edits.");
    }
    journal.install(dir, config_path, usize::MAX)
}

pub(crate) fn commit(
    dir: &Path,
    config_path: &Path,
    config: &Config,
    file: &RoomsFile,
    original: String,
    (old, new): (&str, &str),
    slug: &str,
) -> Result<(), String> {
    let _lock = state::collection_lock(dir)?;
    if pending(dir) {
        return Err("Restart the relay to complete the previous rename".into());
    }
    let mut last: state::LastRead = read(&state::LastRead::path(dir))?;
    if let Some(row) = last.rooms.get_mut(slug) {
        if crate::rooms::nfc(&row.name) != crate::rooms::nfc(old) {
            return Err("Last read belongs to a different room".into());
        }
        row.name = new.to_owned();
    }
    let mut failing: state::RoomsFailing = read(&state::RoomsFailing::path(dir))?;
    failing.rooms.remove(slug);
    failing.resolved.remove(slug);
    let journal = Journal {
        original_config: Some(original),
        config: serde_yaml::to_string(config).map_err(|e| e.to_string())?,
        registry: encode(file)?,
        dedupe: crate::poller::renamed_dedupe(dir, old, new)?,
        files: crate::files::renamed_files(dir, old, new)?,
        last: encode(&last)?,
        failing: encode(&failing)?,
    };
    // Until the journal is durable, startup has nothing to recover.
    let current = fs::read_to_string(config_path).map_err(|e| {
        format!(
            "Cannot recheck {}: {e}. Check config.yaml and reload the relay.",
            config_path.display()
        )
    })?;
    if journal.original_config.as_ref() != Some(&current) {
        return Err("Config changed on disk. Reload the relay".into());
    }
    write_atomic_private(&dir.join(JOURNAL), encode(&journal)?.as_bytes())?;
    journal.install(dir, config_path, usize::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn legacy_rename_still_installs_the_journal_config() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let path = dir.join("config.yaml");
        let config = Config {
            sync_root: dir.join("bus").display().to_string(),
            ..Default::default()
        };
        let installed = serde_yaml::to_string(&config).unwrap();
        let legacy = serde_json::json!({
            "config":installed, "registry":"{}", "dedupe":"{}", "files":"{}", "last":"{}", "failing":"{}"
        });
        fs::write(dir.join(JOURNAL), legacy.to_string()).unwrap();
        fs::write(&path, "# pre-upgrade configuration").unwrap();
        let held = state::collection_lock(dir).unwrap();
        assert!(recover_rename(dir, &path)
            .unwrap_err()
            .contains("another collector"));
        assert!(pending(dir));
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "# pre-upgrade configuration"
        );
        drop(held);
        recover_rename(dir, &path).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), installed);
        assert!(fs::read_to_string(dir.join("relay.log"))
            .unwrap()
            .contains("without checking for edits"));
        assert!(!pending(dir));
    }

    #[test]
    fn restart_completes_each_interrupted_rename() {
        for boundary in 0..=6 {
            for restore_original in [false, true] {
                check_recovery(boundary, restore_original);
            }
        }
    }

    fn check_recovery(boundary: usize, restore_original: bool) {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let config_path = dir.join("config.yaml");
        let config = Config {
            sync_root: dir.join("bus").display().to_string(),
            ..Default::default()
        };
        let original =
            "# original settings\n".to_owned() + &serde_yaml::to_string(&config).unwrap();
        fs::write(&config_path, &original).unwrap();
        let journal = Journal {
            original_config: Some(original.clone()),
            config: serde_yaml::to_string(&config).unwrap(),
            registry: "registry".into(),
            dedupe: "dedupe".into(),
            files: "files".into(),
            last: "last".into(),
            failing: "failing".into(),
        };
        write_atomic_private(&dir.join(JOURNAL), encode(&journal).unwrap().as_bytes()).unwrap();
        if boundary == 6 {
            // Config published, journal removal interrupted.
            fs::write(&config_path, &journal.config).unwrap();
        } else {
            assert!(journal.install(dir, &config_path, boundary).is_err());
        }
        let before = fs::read_to_string(&config_path).unwrap();
        let edit = "sync_root: /changed\n";
        fs::write(&config_path, edit).unwrap();
        let error = recover_rename(dir, &config_path).unwrap_err();
        assert!(
            error.contains("config.yaml")
                && error.contains("restart")
                && error.contains("Move config.yaml aside")
                && error.contains("Reapply")
        );
        assert_eq!(fs::read_to_string(&config_path).unwrap(), edit);
        let saved = dir.join("saved.yaml");
        fs::rename(&config_path, &saved).unwrap();
        assert!(!pending_config_edited(dir, &config_path));
        assert!(!config_path.exists());
        if restore_original {
            fs::write(&config_path, before).unwrap();
        }
        assert!(pending(dir));
        recover_rename(dir, &config_path).unwrap();
        recover_rename(dir, &config_path).unwrap();
        assert!(!pending(dir));
        assert_eq!(fs::read_to_string(saved).unwrap(), edit);
        for (path, expected) in [
            ("dedupe.json", "dedupe"),
            ("files.json", "files"),
            ("last-read.json", "last"),
            ("rooms-failing.json", "failing"),
            ("bus/rooms/rooms.json", "registry"),
            ("config.yaml", journal.config.as_str()),
        ] {
            assert_eq!(fs::read_to_string(dir.join(path)).unwrap(), expected);
        }
    }
}
