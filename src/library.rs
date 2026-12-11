//! The recordings open in the window: which cameras they hold, and where every frame of
//! every camera is, so any moment can be shown without reading the recordings again.

use crate::convert::{require_media, scan_media};
use crate::mp4in::{self, Layout};
use crate::video::Format;
use crate::{naming, reader};
use anyhow::{Context, Result};
use memmap2::Mmap;
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

/// Where one frame's bytes are.
enum Place {
    /// In a recording file, as they are.
    File { file: u32, offset: u64, length: u32 },
    /// In an MP4 file, as the file stores it (length-prefixed); made into Annex-B when asked
    /// for, using the layout kept for that file.
    Video { file: u32, offset: u64, length: u32 },
    /// Kept in memory, because the recorder compressed that part of the file and the
    /// bytes cannot be read straight from it.
    Memory(Box<[u8]>),
}

pub struct FrameRef {
    /// Where the frame sits on the camera's clock, nanoseconds since 1970 UTC: its recorded
    /// time, moved forward where needed so these times never run backwards in stored
    /// order. Frames are found by this time.
    pub time: u64,
    /// When the frame is shown, on the same clock. The same as `time`, except in a video
    /// whose encoder stores some frames before frames shown earlier: there, `time` is
    /// pushed forward and this keeps the real moment.
    pub shown: u64,
    pub keyframe: bool,
    /// Cannot be decoded when playing starts at the keyframe before it, as after a jump.
    pub leading: bool,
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
    /// The camera is an MP4 file that was opened, not a recording.
    pub is_video: bool,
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
    /// For each map: how an MP4's frames are stored; None for a recording.
    layouts: Vec<Option<Layout>>,
    pub recordings: usize,
    /// MP4 files opened as cameras.
    pub videos: usize,
    pub cameras: Vec<Camera>,
    /// Recordings that could not be used, with the reason in plain words.
    pub problems: Vec<String>,
}

impl Library {
    /// Reads through `inputs` (recordings and MP4 videos, or folders of them; see
    /// `scan_media` for which files a folder gives). `progress` is told how
    /// many recordings are done out of how many. Setting `cancel` stops early with what
    /// was found so far.
    pub fn open(
        inputs: &[PathBuf],
        progress: &mut dyn FnMut(usize, usize),
        cancel: &AtomicBool,
    ) -> Result<Self> {
        let found = require_media(scan_media(inputs)?)?;
        let files = found.recordings;
        let video_files = found.videos;
        let total = files.len() + video_files.len();
        let mut cameras: BTreeMap<(PathBuf, String), Camera> = BTreeMap::new();
        let mut library = Self {
            maps: Vec::new(),
            layouts: Vec::new(),
            recordings: files.len(),
            videos: video_files.len(),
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
                    progress(index + 1, total);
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
                    is_video: false,
                });
                if !seen_here.contains(&key) {
                    seen_here.push(key);
                    camera.files += 1;
                }
                camera.bytes += frame.data.len() as u64;
                // A format that cannot be played has no keyframes and no codec, so the
                // viewer says the camera cannot be played.
                let format = Format::from_name(frame.format);
                let keyframe = format.is_some_and(|f| f.is_keyframe(frame.data));
                if camera.first_picture.is_none() && keyframe {
                    if let Some(codec) = format.and_then(|f| f.codec_string(frame.data)) {
                        camera.codec = Some(codec);
                        camera.first_picture = Some(camera.frames.len());
                    }
                }
                let earliest = camera.frames.last().map_or(0, |previous| previous.time + 1);
                let time = frame.log_time.max(earliest);
                camera.frames.push(FrameRef {
                    time,
                    shown: time,
                    keyframe,
                    leading: format.is_some_and(|f| f.needs_pictures_before_keyframe(frame.data)),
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
            library.layouts.push(None);
            progress(index + 1, total);
        }
        library.cameras = cameras.into_values().collect();
        for (index, path) in video_files.iter().enumerate() {
            if cancel.load(Ordering::Relaxed) {
                break;
            }
            if let Err(e) = library.add_video(path) {
                let name = path.file_name().unwrap_or_default().to_string_lossy();
                library
                    .problems
                    .push(format!("{name} cannot be read: {e:#}"));
            }
            progress(files.len() + index + 1, total);
        }
        Ok(library)
    }

    /// Opens one MP4 as a camera of its own. Nothing is added if it cannot be used.
    fn add_video(&mut self, path: &Path) -> Result<()> {
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        let map = File::open(path)
            .and_then(|file| {
                // SAFETY: as for recordings above: the map is read only.
                unsafe { Mmap::map(&file) }
            })
            .with_context(|| format!("cannot open {name}"))?;
        let mut frames: Vec<FrameRef> = Vec::new();
        let mut bytes = 0u64;
        let file = self.maps.len() as u32;
        let (_, layout) = mp4in::index_mp4(path, |sample| {
            bytes += u64::from(sample.length);
            // An MP4 with no start time counts from zero; times still never run backwards.
            let earliest = frames.last().map_or(0, |previous| previous.time + 1);
            frames.push(FrameRef {
                time: sample.time.max(earliest),
                shown: sample.time,
                keyframe: sample.keyframe,
                leading: sample.leading,
                place: Place::Video {
                    file,
                    offset: sample.offset,
                    length: sample.length,
                },
            });
            Ok(())
        })?;
        if frames.is_empty() {
            anyhow::bail!("there is no video in it");
        }
        let mut camera = Camera {
            label: path
                .file_stem()
                .unwrap_or_default()
                .to_string_lossy()
                .to_string(),
            folder: path.parent().unwrap_or(Path::new("")).to_path_buf(),
            files: 1,
            bytes,
            format: layout.format().into(),
            cut_off_files: 0,
            codec: None,
            first_picture: None,
            frames,
            is_video: true,
        };
        // The first keyframe that tells a decoder what the stream is.
        for (index, frame) in camera.frames.iter().enumerate().filter(|(_, f)| f.keyframe) {
            let Some(bytes) = stored_frame(&map, Some(&layout), &frame.place) else {
                continue;
            };
            if let Some(codec) = layout.codec_string(&bytes) {
                camera.codec = Some(codec);
                camera.first_picture = Some(index);
                break;
            }
        }
        self.maps.push(map);
        self.layouts.push(Some(layout));
        self.cameras.push(camera);
        Ok(())
    }

    /// One frame's bytes (Annex-B), if there is such a frame.
    pub fn frame(&self, camera: usize, index: usize) -> Option<Cow<'_, [u8]>> {
        let place = &self.cameras.get(camera)?.frames.get(index)?.place;
        let file = match place {
            Place::File { file, .. } | Place::Video { file, .. } => *file as usize,
            Place::Memory(bytes) => return Some(Cow::Borrowed(bytes)),
        };
        stored_frame(
            self.maps.get(file)?,
            self.layouts.get(file)?.as_ref(),
            place,
        )
    }
}

/// A frame read out of its file's map: as they are for a recording, converted from the
/// MP4's storage form for a video. None for a place that is not in a file.
fn stored_frame<'a>(
    map: &'a Mmap,
    layout: Option<&Layout>,
    place: &Place,
) -> Option<Cow<'a, [u8]>> {
    match place {
        Place::File { offset, length, .. } => {
            let start = *offset as usize;
            map.get(start..start + *length as usize).map(Cow::Borrowed)
        }
        Place::Video { offset, length, .. } => {
            let start = *offset as usize;
            let sample = map.get(start..start + *length as usize)?;
            let mut frame = Vec::new();
            layout?.frame(sample, &mut frame)?;
            Some(Cow::Owned(frame))
        }
        Place::Memory(_) => None,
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

    #[test]
    fn a_video_that_cannot_be_read_is_a_problem_not_a_failure() {
        crate::init().unwrap();
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("broken.mp4"), b"not a video").unwrap();
        let library = Library::open(
            &[dir.path().to_path_buf()],
            &mut |_, _| {},
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!((library.videos, library.cameras.len()), (1, 0));
        assert!(
            library.problems[0].starts_with("broken.mp4 cannot be read"),
            "{:?}",
            library.problems
        );
    }
}
