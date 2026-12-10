//! Where videos, pictures and clips are saved.
//!
//! By default a set of recordings gets an `mp4` folder beside it. The person can instead
//! name one place for everything; each set of recordings then gets its own folder there,
//! named by date, so sets never mix. Either way a folder can be chosen for the set at hand.

use crate::{convert, naming, timeutil};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// How the viewer decodes video for playback.
#[derive(Debug, Default, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Decoding {
    /// The graphics card or the chip's video decoder.
    Hardware,
    /// The processor only.
    Software,
    /// The system decides: its video hardware when it can, the processor otherwise.
    // Last, as serde requires of the variant that catches unknown names: a settings file
    // from a newer version may name a choice this one does not know, and that should
    // read as automatic rather than spoil the whole file.
    #[default]
    #[serde(other)]
    Automatic,
}

/// What the person has set, kept between runs.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Settings {
    /// The one place everything is saved under; none means beside the recordings.
    pub save_location: Option<PathBuf>,
    pub decoding: Decoding,
}

impl Settings {
    /// Reads the settings file. A missing or damaged file gives the defaults: losing a
    /// preference is better than the program not starting.
    pub fn load(file: &Path) -> Self {
        std::fs::read(file)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }

    pub fn store(&self, file: &Path) -> Result<()> {
        if let Some(folder) = file.parent() {
            std::fs::create_dir_all(folder)
                .with_context(|| format!("cannot create {}", folder.display()))?;
        }
        let text = serde_json::to_vec_pretty(self).context("cannot write the settings")?;
        std::fs::write(file, text).with_context(|| format!("cannot write {}", file.display()))
    }
}

/// Decides the folder for the recordings that are open.
#[derive(Debug, Default)]
pub struct Places {
    pub settings: Settings,
    inputs: Vec<PathBuf>,
    /// When the open recordings start, for naming their folder by date.
    first: Option<u64>,
    /// A folder picked for this set alone.
    chosen: Option<PathBuf>,
}

impl Places {
    /// New recordings were opened. A folder picked for the previous set is kept only
    /// while that set stays open.
    pub fn opened(&mut self, inputs: &[PathBuf], first: Option<u64>) {
        self.inputs = inputs.to_vec();
        self.first = first;
    }

    /// The recordings that are open.
    pub fn inputs(&self) -> &[PathBuf] {
        &self.inputs
    }

    pub fn choose(&mut self, folder: PathBuf) {
        self.chosen = Some(folder);
    }

    pub fn use_default(&mut self) {
        self.chosen = None;
    }

    pub fn chosen(&self) -> bool {
        self.chosen.is_some()
    }

    /// The folder this set's videos go in. Pictures and clips go in folders inside it.
    pub fn out_dir(&self) -> PathBuf {
        if let Some(chosen) = &self.chosen {
            return chosen.clone();
        }
        match &self.settings.save_location {
            None => convert::default_out_dir(&self.inputs),
            Some(location) => location.join(self.set_name()),
        }
    }

    /// A folder name for this set: the date it starts and the name of the folder the
    /// recordings are in, such as `2026-01-02_harbour-run`.
    fn set_name(&self) -> String {
        let first = self.inputs.first();
        let folder = first
            .and_then(|input| {
                if input.is_dir() {
                    Some(input.as_path())
                } else {
                    input.parent()
                }
            })
            .and_then(Path::file_name)
            .map(|name| naming::sanitize(&name.to_string_lossy()));
        let date = self
            .first
            .map(|ns| timeutil::for_file_name(ns)[..10].to_string());
        match (date, folder) {
            (Some(date), Some(folder)) => format!("{date}_{folder}"),
            (Some(only), None) | (None, Some(only)) => only,
            (None, None) => "recordings".to_string(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOON_2_JAN_2026: u64 = 1_767_355_200_000_000_000;

    #[test]
    fn by_default_videos_go_beside_the_recordings() {
        let dir = tempfile::tempdir().unwrap();
        let mut places = Places::default();
        places.opened(&[dir.path().to_path_buf()], Some(NOON_2_JAN_2026));
        assert_eq!(places.out_dir(), dir.path().join("mp4"));
        assert!(!places.chosen());
    }

    #[test]
    fn a_save_location_gets_a_dated_folder_per_set() {
        let recordings = tempfile::tempdir().unwrap();
        let set = recordings.path().join("harbour run");
        std::fs::create_dir(&set).unwrap();
        let mut places = Places {
            settings: Settings {
                save_location: Some(PathBuf::from("/videos")),
                ..Settings::default()
            },
            ..Places::default()
        };

        places.opened(std::slice::from_ref(&set), Some(NOON_2_JAN_2026));
        assert_eq!(
            places.out_dir(),
            Path::new("/videos/2026-01-02_harbour-run")
        );

        // A recording named directly belongs to the folder it is in.
        places.opened(&[set.join("a.mcap")], None);
        assert_eq!(places.out_dir(), Path::new("/videos/harbour-run"));
    }

    #[test]
    fn a_folder_chosen_for_this_set_wins_until_the_default_is_asked_for() {
        let mut places = Places {
            settings: Settings {
                save_location: Some(PathBuf::from("/videos")),
                ..Settings::default()
            },
            ..Places::default()
        };
        places.opened(&[PathBuf::from("/recordings/a.mcap")], None);
        places.choose(PathBuf::from("/elsewhere"));
        assert_eq!(
            (places.out_dir(), places.chosen()),
            (PathBuf::from("/elsewhere"), true)
        );
        places.use_default();
        assert_eq!(places.out_dir(), Path::new("/videos/recordings"));
    }

    #[test]
    fn settings_survive_a_restart_and_a_damaged_file_gives_the_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("deeper").join("settings.json");
        assert_eq!(Settings::load(&file), Settings::default());

        let settings = Settings {
            save_location: Some(PathBuf::from("/videos")),
            decoding: Decoding::Software,
        };
        settings.store(&file).unwrap();
        assert_eq!(Settings::load(&file), settings);

        // A file written before a setting existed, or naming a choice this version does
        // not know, keeps everything it does understand.
        std::fs::write(&file, br#"{ "saveLocation": "/videos" }"#).unwrap();
        assert_eq!(Settings::load(&file).decoding, Decoding::Automatic);
        std::fs::write(
            &file,
            br#"{ "saveLocation": "/videos", "decoding": "quantum" }"#,
        )
        .unwrap();
        assert_eq!(
            Settings::load(&file),
            Settings {
                save_location: Some(PathBuf::from("/videos")),
                decoding: Decoding::Automatic
            }
        );

        std::fs::write(&file, b"{ not json").unwrap();
        assert_eq!(Settings::load(&file), Settings::default());
    }
}
