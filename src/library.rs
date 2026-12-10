//! The recordings open in the window: which cameras they hold, and where every frame of
//! every camera is, so any moment can be shown without reading the recordings again.

use crate::convert::{require_recordings, scan_recordings};
use crate::{h264, naming, reader};
use anyhow::{Context, Result};
use memmap2::Mmap;
use std::collections::BTreeMap;
use std::fs::File;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};

/// Where one frame's bytes are.
enum Place {
    /// In a recording file, as they are.
    File { file: u32, offset: u64, length: u32 },
    /// Kept in memory, because the recorder compressed that part of the file and the
    /// bytes cannot be read straight from it.
    Memory(Box<[u8]>),
}

pub struct FrameRef {
    /// When the frame is shown, nanoseconds since 1970 UTC: its recorded time, moved
    /// forward where needed so a camera's times never run backwards.
    pub time: u64,
    pub keyframe: bool,
    place: Place,
}

/// One camera found in the recordings.
pub struct Camera {
    /// The camera's name as recorded.
    pub label: String,
    /// Folder its recordings are in; cameras in different folders are different cameras.
    pub folder: PathBuf,
    pub files: usize,
    /// Bytes of video, close to the size of the MP4 it becomes.
    pub bytes: u64,
    /// Video format as recorded (`h264`).
    pub format: String,
    /// How many of its recordings were cut off mid-write.
    pub cut_off_files: usize,
    /// What a decoder needs to be told about the stream (`avc1.PPCCLL`), and the first
    /// frame a picture can be made from. None if the camera has no such frame.
    pub codec: Option<String>,
    pub first_picture: Option<usize>,
    /// Every frame in recorded order.
    pub frames: Vec<FrameRef>,
}

impl Camera {
    /// Earliest and latest frame times.
    pub fn span(&self) -> (u64, u64) {
        (
            self.frames.first().map_or(0, |f| f.time),
            self.frames.last().map_or(0, |f| f.time),
        )
    }
}

pub struct Library {
    maps: Vec<Mmap>,
    pub recordings: usize,
    pub cameras: Vec<Camera>,
    /// Recordings that could not be used, with the reason in plain words.
    pub problems: Vec<String>,
}

impl Library {
    /// Reads through `inputs` (recordings, or folders of them). `progress` is told how
    /// many recordings are done out of how many. Setting `cancel` stops early with what
    /// was found so far.
    pub fn open(
        inputs: &[PathBuf],
        progress: &mut dyn FnMut(usize, usize),
        cancel: &AtomicBool,
    ) -> Result<Self> {
        let found = require_recordings(scan_recordings(inputs)?)?;
        let files = found.recordings;
        let mut cameras: BTreeMap<(PathBuf, String), Camera> = BTreeMap::new();
        let mut library = Self {
            maps: Vec::new(),
            recordings: files.len(),
            cameras: Vec::new(),
            // Folders that could not be looked in are the first problems to report.
            problems: found.skipped,
        };
        for (index, path) in files.iter().enumerate() {
            if cancel.load(Ordering::Relaxed) {
                break;
            }
            let name = path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .to_string();
            let folder = path
                .parent()
                .unwrap_or(std::path::Path::new(""))
                .to_path_buf();
            let map = File::open(path)
                .and_then(|file| {
                    // SAFETY: the map is read only; if another program truncates the file
                    // while it is open here, the worst case is a crash, the same as
                    // reading any file that vanishes.
                    unsafe { Mmap::map(&file) }
                })
                .with_context(|| format!("cannot open {name}"));
            let map = match map {
                Ok(map) => map,
                Err(e) => {
                    library.problems.push(format!("{e:#}"));
                    progress(index + 1, files.len());
                    continue;
                }
            };
            let file = library.maps.len() as u32;
            let mut seen_here: Vec<(PathBuf, String)> = Vec::new();
            let read = reader::read_video_in(&map, |frame| {
                let key = (folder.clone(), frame.topic.to_string());
                let camera = cameras.entry(key.clone()).or_insert_with(|| Camera {
                    label: naming::camera_label(frame.topic).to_string(),
                    folder: folder.clone(),
                    files: 0,
                    bytes: 0,
                    format: frame.format.to_string(),
                    cut_off_files: 0,
                    codec: None,
                    first_picture: None,
                    frames: Vec::new(),
                });
                if !seen_here.contains(&key) {
                    seen_here.push(key);
                    camera.files += 1;
                }
                camera.bytes += frame.data.len() as u64;
                let keyframe = h264::is_keyframe(frame.data);
                if camera.first_picture.is_none() && keyframe {
                    if let Some(codec) = h264::codec_string(frame.data) {
                        camera.codec = Some(codec);
                        camera.first_picture = Some(camera.frames.len());
                    }
                }
                let earliest = camera.frames.last().map_or(0, |previous| previous.time + 1);
                camera.frames.push(FrameRef {
                    time: frame.log_time.max(earliest),
                    keyframe,
                    place: match frame.position {
                        Some(offset) => Place::File {
                            file,
                            offset,
                            length: frame.data.len() as u32,
                        },
                        None => Place::Memory(frame.data.into()),
                    },
                });
                Ok(())
            });
            match read {
                Err(e) => library
                    .problems
                    .push(format!("{name} cannot be read: {e:#}")),
                Ok(read) => {
                    if read.frames == 0 {
                        library
                            .problems
                            .push(format!("{name} has no camera video in it"));
                    }
                    if read.cut_off.is_some() {
                        for key in &seen_here {
                            cameras
                                .get_mut(key)
                                .expect("seen cameras exist")
                                .cut_off_files += 1;
                        }
                    }
                }
            }
            library.maps.push(map);
            progress(index + 1, files.len());
        }
        library.cameras = cameras.into_values().collect();
        Ok(library)
    }

    /// One frame's bytes (Annex-B), if there is such a frame.
    pub fn frame(&self, camera: usize, index: usize) -> Option<&[u8]> {
        match &self.cameras.get(camera)?.frames.get(index)?.place {
            Place::File {
                file,
                offset,
                length,
            } => {
                let start = *offset as usize;
                self.maps
                    .get(*file as usize)?
                    .get(start..start + *length as usize)
            }
            Place::Memory(bytes) => Some(bytes),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_that_is_not_a_recording_is_listed_as_a_problem() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("broken.mcap"), b"not a recording").unwrap();
        let mut steps = Vec::new();
        let library = Library::open(
            &[dir.path().to_path_buf()],
            &mut |done, total| steps.push((done, total)),
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!((library.recordings, library.cameras.len()), (1, 0));
        assert!(
            library.problems[0].starts_with("broken.mcap cannot be read"),
            "{:?}",
            library.problems
        );
        assert_eq!(steps, [(1, 1)]);
    }

    #[test]
    fn nothing_to_open_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        assert!(Library::open(
            &[dir.path().to_path_buf()],
            &mut |_, _| {},
            &AtomicBool::new(false)
        )
        .is_err());
    }
}
