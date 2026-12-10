//! Turns recordings into MP4 files: one video per camera, joined across the recording's
//! files by default, with each frame at the time it was recorded.

use crate::mp4out::{self, Mp4Writer, VideoInfo};
use crate::reader::{self, Frame};
use crate::{h264, naming, timeutil};
use anyhow::{bail, Context, Result};
use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

/// A jump this long between two frames means recording stopped and started again (or a
/// file is missing). The frames after it cannot build on the ones before, so writing
/// waits for the next keyframe.
const GAP_NS: u64 = 1_000_000_000;

/// A break longer than this starts a new video. A shorter one stays in the video as a
/// pause, with the picture frozen until recording picks up again.
const MAX_PAUSE_NS: u64 = 5 * 60 * 1_000_000_000;

/// The most frames kept while waiting for the start of a time range. Cameras send a
/// keyframe every few frames to every few seconds; this is far more than that.
const MAX_RUN_UP_FRAMES: usize = 2000;

/// Spacing given to the first frame after the recorded clock jumps back, when the
/// camera's own frame spacing has not been seen yet.
const DEFAULT_STEP_NS: u64 = 100_000_000;

pub const MANIFEST_NAME: &str = "video_manifest.csv";

pub struct Options {
    pub out_dir: PathBuf,
    /// One video per camera across all its files (true) or one video per file (false).
    pub join: bool,
    /// Keep only frames recorded in this range, nanoseconds since 1970 UTC.
    pub start: Option<u64>,
    pub end: Option<u64>,
    /// Start a new file before a video grows past this many bytes.
    pub split_bytes: Option<u64>,
}

/// One line of the manifest: a video that was written, or a problem that was found.
#[derive(Debug, Clone, PartialEq)]
pub struct Row {
    pub camera: String,
    pub start: Option<u64>,
    pub end: Option<u64>,
    pub file_name: String,
    pub status: String,
}

#[derive(Debug)]
pub struct Summary {
    pub rows: Vec<Row>,
    pub outputs: Vec<PathBuf>,
    pub manifest: PathBuf,
    pub converted: usize,
    pub failed: usize,
    pub empty: usize,
}

/// What [`convert`] reports while it runs.
pub enum Event<'a> {
    /// A line for the person watching.
    Log(&'a str),
    /// How many of the recordings have been read.
    Progress { done: usize, total: usize },
}

/// Where videos go when no folder is chosen: an `mp4` folder next to the first input.
pub fn default_out_dir(inputs: &[PathBuf]) -> PathBuf {
    let first = inputs
        .first()
        .map(PathBuf::as_path)
        .unwrap_or(Path::new("."));
    let base = if first.is_dir() {
        first
    } else {
        first.parent().unwrap_or(first)
    };
    base.join("mp4")
}

/// Returned by [`convert`] when the cancel flag was set. Videos that were unfinished are
/// removed, so no hidden half-written file is left behind. Videos that were already
/// finished and renamed before the cancel stay: they are complete and playable, and
/// deleting footage the person asked to convert is worse than leaving it. No manifest is
/// written for a cancelled run.
#[derive(Debug)]
pub struct Cancelled;

impl fmt::Display for Cancelled {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("cancelled")
    }
}

impl std::error::Error for Cancelled {}

/// The recordings found by [`scan_recordings`], and the folders that could not be read.
#[derive(Debug, Default)]
pub struct Scan {
    pub recordings: Vec<PathBuf>,
    /// `.mp4` videos, only when asked for (see [`scan_media`]); the converter never sees them.
    pub videos: Vec<PathBuf>,
    /// One plain sentence for each folder or entry that was skipped.
    pub skipped: Vec<String>,
}

/// Lists the recordings named by `inputs` (files, or folders searched for `.mcap` files),
/// ordered by folder and then file name, which is time order for a camera's files.
/// A folder that cannot be read is skipped and reported in the result, so one locked
/// system folder does not stop the scan of a whole drive. A folder reached a second time
/// (a link back to a parent) is read once. An empty result is not an error here.
pub fn scan_recordings(inputs: &[PathBuf]) -> Result<Scan> {
    scan(inputs, false)
}

/// As [`scan_recordings`], and also lists `.mp4` videos for the viewer. A folder's videos
/// are listed only when the folder holds no recordings: a folder of recordings usually has
/// an `mp4` folder with the videos made from them, and those must not open as more
/// cameras. A video named directly is always listed.
pub fn scan_media(inputs: &[PathBuf]) -> Result<Scan> {
    scan(inputs, true)
}

fn scan(inputs: &[PathBuf], with_videos: bool) -> Result<Scan> {
    fn walk(dir: &Path, seen: &mut HashSet<PathBuf>, scan: &mut Scan, with_videos: bool) {
        match dir.canonicalize() {
            Ok(real) => {
                if !seen.insert(real) {
                    return;
                }
            }
            Err(e) => {
                scan.skipped
                    .push(format!("cannot open the folder {}: {e}", dir.display()));
                return;
            }
        }
        let entries = match std::fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(e) => {
                scan.skipped
                    .push(format!("cannot open the folder {}: {e}", dir.display()));
                return;
            }
        };
        for entry in entries {
            let path = match entry {
                Ok(entry) => entry.path(),
                Err(e) => {
                    scan.skipped.push(format!(
                        "cannot read all of the folder {}: {e}",
                        dir.display()
                    ));
                    continue;
                }
            };
            if path.is_dir() {
                walk(&path, seen, scan, with_videos);
            } else if has_extension(&path, "mcap") {
                scan.recordings.push(path);
            } else if with_videos && has_extension(&path, "mp4") {
                scan.videos.push(path);
            }
        }
    }

    let mut scan = Scan::default();
    let mut seen = HashSet::new();
    for input in inputs {
        if input.is_dir() {
            let (recordings, videos) = (scan.recordings.len(), scan.videos.len());
            walk(input, &mut seen, &mut scan, with_videos);
            if scan.recordings.len() > recordings {
                scan.videos.truncate(videos);
            }
        } else if with_videos && has_extension(input, "mp4") && input.exists() {
            scan.videos.push(input.clone());
        } else if input.exists() {
            scan.recordings.push(input.clone());
        } else {
            bail!("{} does not exist", input.display());
        }
    }
    scan.recordings
        .sort_by(|a, b| (a.parent(), a.file_name()).cmp(&(b.parent(), b.file_name())));
    scan.recordings.dedup();
    scan.videos
        .sort_by(|a, b| (a.parent(), a.file_name()).cmp(&(b.parent(), b.file_name())));
    scan.videos.dedup();
    Ok(scan)
}

/// `inputs` without the `.mp4` files named in them: the viewer opens those, but they are
/// already videos, so the converter must not be given them.
pub fn without_videos(inputs: &[PathBuf]) -> Vec<PathBuf> {
    let is_video = |path: &PathBuf| path.is_file() && has_extension(path, "mp4");
    inputs.iter().filter(|p| !is_video(p)).cloned().collect()
}

fn has_extension(path: &Path, extension: &str) -> bool {
    path.extension()
        .is_some_and(|e| e.eq_ignore_ascii_case(extension))
}

/// An error for a scan that found no recording and no video.
pub fn require_media(scan: Scan) -> Result<Scan> {
    if scan.videos.is_empty() {
        return require_recordings(scan);
    }
    Ok(scan)
}

/// An error for a scan that found nothing, saying why when folders were skipped.
pub fn require_recordings(scan: Scan) -> Result<Scan> {
    if !scan.recordings.is_empty() {
        return Ok(scan);
    }
    if scan.skipped.is_empty() {
        bail!("no .mcap recordings found");
    }
    bail!("no .mcap recordings found ({})", scan.skipped.join("; "));
}

/// As [`scan_recordings`], for callers that only need the list. Fails when there is none.
pub fn find_recordings(inputs: &[PathBuf]) -> Result<Vec<PathBuf>> {
    Ok(require_recordings(scan_recordings(inputs)?)?.recordings)
}

/// What the converter needs from the MP4 writer. The program uses FFmpeg through this;
/// tests substitute a recorder, because a real writer needs real video to probe.
trait Backend {
    /// Reads the picture size from one keyframe.
    fn probe(&self, keyframe: &[u8]) -> Result<VideoInfo>;
    /// Starts a file at `path`; `start` is when its first frame was recorded.
    fn create(
        &self,
        path: &Path,
        parameter_sets: &[u8],
        info: &VideoInfo,
        start: u64,
    ) -> Result<Box<dyn Sink>>;
}

/// One MP4 file being written.
trait Sink {
    fn write(&mut self, time: u64, frame: &[u8], keyframe: bool) -> Result<()>;
    fn frames(&self) -> u64;
    fn bytes(&self) -> u64;
    /// Completes the file; `frame_spacing_ns` is how long the last frame is shown.
    fn finish(self: Box<Self>, frame_spacing_ns: u64) -> Result<()>;
}

struct Ffmpeg;

impl Backend for Ffmpeg {
    fn probe(&self, keyframe: &[u8]) -> Result<VideoInfo> {
        mp4out::probe(keyframe)
    }

    fn create(
        &self,
        path: &Path,
        parameter_sets: &[u8],
        info: &VideoInfo,
        start: u64,
    ) -> Result<Box<dyn Sink>> {
        Ok(Box::new(Mp4Writer::create(
            path,
            parameter_sets,
            info,
            start,
        )?))
    }
}

impl Sink for Mp4Writer {
    fn write(&mut self, time: u64, frame: &[u8], keyframe: bool) -> Result<()> {
        Mp4Writer::write(self, time, frame, keyframe)
    }

    fn frames(&self) -> u64 {
        Mp4Writer::frames(self)
    }

    fn bytes(&self) -> u64 {
        Mp4Writer::bytes(self)
    }

    fn finish(self: Box<Self>, frame_spacing_ns: u64) -> Result<()> {
        Mp4Writer::finish(*self, frame_spacing_ns)
    }
}

/// One finished or in-progress output file.
struct Part {
    path: PathBuf,
    /// Recorded time of the first frame; names the file.
    first: u64,
    /// Earliest and latest recorded times. They differ from first and last frame only
    /// when the recorded clock jumped back.
    earliest: u64,
    latest: u64,
    frames: u64,
    /// The file has its final name. Until then dropping the part removes the file, so
    /// no error or cancel can leave a hidden half-written file behind.
    published: bool,
}

impl Drop for Part {
    fn drop(&mut self) {
        if !self.published {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// The video being built for one camera.
struct Track {
    // The writer comes first so its file is closed before the parts' files are removed.
    writer: Option<Box<dyn Sink>>,
    label: String,
    /// Makes this track's temporary file names unique within a run.
    id: usize,
    setup: Option<(Vec<u8>, VideoInfo)>,
    current: Option<Part>,
    parts: Vec<Part>,
    needs_keyframe: bool,
    /// Frames since the last keyframe, kept while a time range has not started yet.
    run_up: Vec<(u64, Vec<u8>)>,
    last: Option<u64>,
    /// Added to recorded times so the video's own clock never runs backwards.
    shift: u64,
    /// The camera's latest normal frame spacing.
    step: u64,
    in_range: u64,
    skipped: u64,
    cut_off_sources: u32,
    /// Got frames from the file being read now.
    touched: bool,
    /// Why this camera cannot be written (any further).
    problem: Option<String>,
}

impl Track {
    fn new(topic: &str, id: usize) -> Self {
        Self::with_label(naming::camera_label(topic).to_string(), id)
    }

    fn with_label(label: String, id: usize) -> Self {
        Self {
            writer: None,
            label,
            id,
            setup: None,
            current: None,
            parts: Vec::new(),
            needs_keyframe: true,
            run_up: Vec::new(),
            last: None,
            shift: 0,
            step: DEFAULT_STEP_NS,
            in_range: 0,
            skipped: 0,
            cut_off_sources: 0,
            touched: false,
            problem: None,
        }
    }

    fn in_range(options: &Options, frame: &Frame) -> bool {
        let before = options.start.is_some_and(|start| frame.log_time < start);
        let after = options.end.is_some_and(|end| frame.log_time > end);
        !before && !after
    }

    /// Whether this frame comes after a break too long to keep in the video being written.
    fn breaks_here(&self, options: &Options, frame: &Frame) -> bool {
        let writing = self.writer.is_some() || !self.parts.is_empty();
        match self.last {
            Some(last) if writing && self.problem.is_none() && Self::in_range(options, frame) => {
                frame.log_time > last.saturating_add(MAX_PAUSE_NS)
            }
            _ => false,
        }
    }

    /// A fresh track for the same camera, for the recording that follows a break.
    fn successor(&self, id: usize) -> Self {
        Self {
            setup: self.setup.clone(),
            problem: self.problem.clone(),
            ..Self::with_label(self.label.clone(), id)
        }
    }

    fn feed(&mut self, backend: &dyn Backend, options: &Options, frame: &Frame) -> Result<()> {
        self.touched = true;
        if self.problem.is_some() {
            return Ok(());
        }
        if !matches!(frame.format, "h264" | "avc") {
            let format = if frame.format.is_empty() {
                "unnamed"
            } else {
                frame.format
            };
            self.problem = Some(format!("{format} video is not supported, only H.264"));
            return Ok(());
        }
        if options.end.is_some_and(|end| frame.log_time > end) {
            return Ok(());
        }
        if options.start.is_some_and(|start| frame.log_time < start) {
            self.keep_run_up(frame);
            return Ok(());
        }
        // Unless the first frame in the range is a keyframe, it builds on the frames since
        // the keyframe before it, so the video starts with those: just before the start
        // asked for, never after it.
        let run_up = std::mem::take(&mut self.run_up);
        if !h264::is_keyframe(frame.data) {
            for (log_time, data) in run_up {
                self.write(backend, options, log_time, &data)?;
                if self.problem.is_some() {
                    return Ok(());
                }
            }
        }
        self.write(backend, options, frame.log_time, frame.data)
    }

    /// Remembers the frames since the last keyframe while the start of the range has not
    /// been reached.
    fn keep_run_up(&mut self, frame: &Frame) {
        if h264::is_keyframe(frame.data) {
            self.run_up.clear();
        } else if self.run_up.is_empty() || self.run_up.len() >= MAX_RUN_UP_FRAMES {
            // No keyframe to start from, or a stream that goes very long without one:
            // the video will start at the first keyframe inside the range instead.
            self.run_up.clear();
            return;
        }
        self.run_up.push((frame.log_time, frame.data.to_vec()));
    }

    /// Takes one frame into the video being written.
    fn write(
        &mut self,
        backend: &dyn Backend,
        options: &Options,
        log_time: u64,
        data: &[u8],
    ) -> Result<()> {
        self.in_range += 1;
        if let Some(last) = self.last {
            if log_time.saturating_add(GAP_NS) < last {
                // The recorded clock jumped back (a clock correction, or files from two
                // sessions). The video carries on right after the previous frame, and
                // from here its clock runs ahead of the recorded one by the jump.
                let shift = self
                    .shift
                    .checked_add(last - log_time)
                    .and_then(|shift| shift.checked_add(self.step));
                let Some(shift) = shift else {
                    self.problem = Some(TIMES_OUT_OF_RANGE.to_string());
                    return Ok(());
                };
                self.shift = shift;
                self.needs_keyframe = true;
            } else if log_time > last.saturating_add(GAP_NS) {
                self.needs_keyframe = true;
            } else if log_time > last {
                self.step = log_time - last;
            }
        }
        self.last = Some(log_time);
        let Some(time) = log_time.checked_add(self.shift) else {
            self.problem = Some(TIMES_OUT_OF_RANGE.to_string());
            return Ok(());
        };

        let keyframe = h264::is_keyframe(data);
        if keyframe {
            if let Some(parameter_sets) = h264::parameter_sets(data) {
                let known = self.setup.as_ref().map(|(sets, _)| sets);
                if known != Some(&parameter_sets) {
                    let info = match backend.probe(data) {
                        Ok(info) if info.reorders_frames => {
                            self.problem =
                                Some("video with reordered frames is not supported".to_string());
                            return Ok(());
                        }
                        Ok(info) => info,
                        Err(e) => {
                            self.problem = Some(format!("{e:#}"));
                            return Ok(());
                        }
                    };
                    // The camera restarted with other settings (another picture size, for
                    // one): what follows needs a header of its own, so a new video starts.
                    self.close_part()?;
                    self.setup = Some((parameter_sets, info));
                }
            }
        }
        if self.needs_keyframe {
            // Frames before a keyframe build on pictures we do not have.
            if !keyframe || self.setup.is_none() {
                self.skipped += 1;
                return Ok(());
            }
            self.needs_keyframe = false;
        }

        if let (true, Some(limit), Some(writer)) = (keyframe, options.split_bytes, &self.writer) {
            if writer.frames() > 0 && writer.bytes() + data.len() as u64 > limit {
                self.close_part()?;
            }
        }
        if self.writer.is_none() {
            let (parameter_sets, info) = self
                .setup
                .as_ref()
                .expect("setup is known once writing starts");
            let name = format!(
                ".{}-{}-{}.partial.mp4",
                naming::sanitize(&self.label),
                self.id,
                self.parts.len() + 1
            );
            let path = options.out_dir.join(name);
            self.writer = Some(backend.create(&path, parameter_sets, info, log_time)?);
            self.current = Some(Part {
                path,
                first: log_time,
                earliest: log_time,
                latest: log_time,
                frames: 0,
                published: false,
            });
        }
        self.writer
            .as_mut()
            .expect("writer was just opened")
            .write(time, data, keyframe)?;
        let part = self
            .current
            .as_mut()
            .expect("a part is open while a writer is");
        part.earliest = part.earliest.min(log_time);
        part.latest = part.latest.max(log_time);
        part.frames += 1;
        Ok(())
    }

    fn close_part(&mut self) -> Result<()> {
        if let Some(writer) = self.writer.take() {
            writer.finish(self.step)?;
            self.parts.extend(self.current.take());
        }
        Ok(())
    }
}

const TIMES_OUT_OF_RANGE: &str =
    "the recorded times are too large for a video (the recording's clock is wrong)";

/// How many frames were skipped, as it appears in a video's status.
fn left_out(count: u64) -> String {
    match count {
        1 => "1 frame left out: no keyframe before it".to_string(),
        n => format!("{n} frames left out: no keyframe before them"),
    }
}

struct Run<'a> {
    options: &'a Options,
    report: &'a mut dyn FnMut(Event),
    rows: Vec<Row>,
    outputs: Vec<PathBuf>,
    converted: usize,
    failed: usize,
    empty: usize,
}

impl Run<'_> {
    fn say(&mut self, line: &str) {
        (self.report)(Event::Log(line));
    }

    fn problem(&mut self, camera: &str, status: String) {
        self.say(&format!("    {status}"));
        self.rows.push(Row {
            camera: camera.to_string(),
            start: None,
            end: None,
            file_name: String::new(),
            status,
        });
    }

    /// Lower-case names of everything in the output folder. Names are compared without
    /// regard to case because macOS and Windows treat `Front.mp4` and `front.mp4` as one file.
    fn names_in_out_dir(&self) -> Result<HashSet<String>> {
        let dir = &self.options.out_dir;
        let mut names = HashSet::new();
        for entry in
            std::fs::read_dir(dir).with_context(|| format!("cannot read {}", dir.display()))?
        {
            names.insert(entry?.file_name().to_string_lossy().to_lowercase());
        }
        Ok(names)
    }

    /// Completes a camera's video and gives its temporary files their final names.
    /// `base` is the name without extension when the recording's name decides it;
    /// otherwise the name is the camera plus the time of its first frame. A name that is
    /// already taken in the output folder, by an earlier run or this one, is never reused.
    fn finalize(&mut self, mut track: Track, base: Option<String>) -> Result<()> {
        track.close_part()?;
        let problem = track.problem.take();
        if track.parts.is_empty() {
            if let Some(problem) = problem {
                self.failed += 1;
                self.problem(&track.label, format!("FAILED - {problem}"));
            } else if track.in_range == 0 {
                self.empty += 1;
                self.problem(
                    &track.label,
                    "EMPTY - no frames in the time window".to_string(),
                );
            } else {
                self.failed += 1;
                self.problem(
                    &track.label,
                    "FAILED - no keyframe found, the video cannot be started".to_string(),
                );
            }
            return Ok(());
        }

        let base = base.unwrap_or_else(|| {
            format!(
                "{}_{}",
                naming::sanitize(&track.label),
                timeutil::for_file_name(track.parts[0].first)
            )
        });
        let count = track.parts.len();
        let file_name = |unique: &str, i: usize| {
            if count == 1 {
                format!("{unique}.mp4")
            } else {
                format!("{unique}_part{:02}.mp4", i + 1)
            }
        };
        let taken = self.names_in_out_dir()?;
        let mut unique = base.clone();
        let mut n = 2;
        while (0..count).any(|i| taken.contains(&file_name(&unique, i).to_lowercase())) {
            unique = format!("{base}_{n}");
            n += 1;
        }
        let mut notes = Vec::new();
        match track.cut_off_sources {
            0 => {}
            1 => notes.push("a source file was cut off".to_string()),
            n => notes.push(format!("{n} source files were cut off")),
        }
        if track.skipped > 0 {
            notes.push(left_out(track.skipped));
        }
        let status = if notes.is_empty() {
            "OK".to_string()
        } else {
            format!("OK ({})", notes.join("; "))
        };
        for (i, mut part) in track.parts.drain(..).enumerate() {
            let file_name = file_name(&unique, i);
            let path = self.options.out_dir.join(&file_name);
            std::fs::rename(&part.path, &path)
                .with_context(|| format!("cannot write {}", path.display()))?;
            part.published = true;
            let megabytes = std::fs::metadata(&path)
                .map(|m| m.len() as f64 / 1e6)
                .unwrap_or(0.0);
            self.say(&format!(
                "    -> {file_name} ({} frames, {:.1}s, {megabytes:.1} MB)",
                part.frames,
                (part.latest - part.earliest) as f64 / 1e9
            ));
            self.rows.push(Row {
                camera: track.label.clone(),
                start: Some(part.earliest),
                end: Some(part.latest),
                file_name,
                status: status.clone(),
            });
            self.outputs.push(path);
            self.converted += 1;
        }
        if track.skipped > 0 {
            self.say(&format!(
                "    note: {} frames were left out because no keyframe came before them",
                track.skipped
            ));
        }
        if let Some(problem) = problem {
            // What was written before the problem is kept; the rest of the camera is not.
            self.failed += 1;
            self.problem(
                &track.label,
                format!("FAILED - {problem}; the frames after this point were left out"),
            );
        }
        Ok(())
    }
}

/// Cameras are kept apart by folder as well as topic, so two recorders' files dropped
/// together are never joined into one video.
type TrackKey = (PathBuf, String);

/// Converts `inputs` (recordings, or folders of them) into MP4 files in the output folder
/// and writes a manifest listing them. `report` receives progress. Setting `cancel`
/// stops the run. Whether the run is cancelled or fails, unfinished files are removed;
/// videos already finished stay (see [`Cancelled`]).
pub fn convert(
    inputs: &[PathBuf],
    options: &Options,
    report: &mut dyn FnMut(Event),
    cancel: &AtomicBool,
) -> Result<Summary> {
    convert_with(&Ffmpeg, inputs, options, report, cancel)
}

fn convert_with(
    backend: &dyn Backend,
    inputs: &[PathBuf],
    options: &Options,
    report: &mut dyn FnMut(Event),
    cancel: &AtomicBool,
) -> Result<Summary> {
    let Scan {
        recordings: files,
        skipped,
        ..
    } = require_recordings(scan_recordings(inputs)?)?;
    std::fs::create_dir_all(&options.out_dir)
        .with_context(|| format!("cannot create {}", options.out_dir.display()))?;

    let mut run = Run {
        options,
        report,
        rows: Vec::new(),
        outputs: Vec::new(),
        converted: 0,
        failed: 0,
        empty: 0,
    };
    run.say(&format!(
        "Converting {} recording(s) into {}",
        files.len(),
        options.out_dir.display()
    ));
    for reason in skipped {
        // Not counted as failed: a drive's system folders are often locked, and nothing
        // that was asked for is known to be missing.
        run.problem("", format!("SKIPPED - {reason}"));
    }
    let mut tracks: BTreeMap<TrackKey, Track> = BTreeMap::new();
    // With one video per file, a track closed by a break waits here until the end of its
    // file, when it is known how many cameras the file holds and so how to name it.
    let mut closed_in_file: Vec<Track> = Vec::new();
    let mut next_id = 0;

    let mut work = || -> Result<()> {
        for (index, path) in files.iter().enumerate() {
            let name = path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .to_string();
            let folder = path.parent().unwrap_or(Path::new("")).to_path_buf();
            // A failure to write is the whole run's problem; a failure to read is this file's.
            let mut write_error = None;
            let read = reader::read_video(path, |frame| {
                if cancel.load(Ordering::Relaxed) {
                    return Err(Cancelled.into());
                }
                let key = (folder.clone(), frame.topic.to_string());
                let track = tracks.entry(key).or_insert_with(|| {
                    next_id += 1;
                    Track::new(frame.topic, next_id)
                });
                let mut step = || -> Result<()> {
                    if track.breaks_here(options, &frame) {
                        next_id += 1;
                        let mut finished = std::mem::replace(track, track.successor(next_id));
                        if options.join {
                            run.finalize(finished, None)?;
                        } else {
                            finished.close_part()?;
                            closed_in_file.push(finished);
                        }
                    }
                    track.feed(backend, options, &frame)
                };
                step().inspect_err(|e| write_error = Some(format!("{e:#}")))
            });
            match read {
                Err(e) if e.is::<Cancelled>() => return Err(e),
                Err(e) if write_error.is_some() => return Err(e),
                Err(e) => {
                    run.say(&format!("{name}: cannot be read"));
                    run.failed += 1;
                    run.problem("", format!("FAILED - {name}: {e:#}"));
                }
                Ok(read) => {
                    let cut = if read.cut_off.is_some() {
                        ", cut off (all complete frames kept)"
                    } else {
                        ""
                    };
                    run.say(&format!("{name}: {} video frames{cut}", read.frames));
                    if read.frames == 0 {
                        run.empty += 1;
                        run.problem("", format!("EMPTY - {name} has no camera video in it"));
                    }
                    if read.unreadable > 0 {
                        run.failed += 1;
                        run.problem(
                            "",
                            format!(
                                "FAILED - {name}: {} video messages could not be read and were left out",
                                read.unreadable
                            ),
                        );
                    }
                    let cut_off = u32::from(read.cut_off.is_some());
                    for track in tracks.values_mut().filter(|t| t.touched) {
                        track.cut_off_sources += cut_off;
                        track.touched = false;
                    }
                    // A track closed by a break was fed by this file too.
                    for track in closed_in_file.iter_mut().filter(|t| t.touched) {
                        track.cut_off_sources += cut_off;
                        track.touched = false;
                    }
                }
            }
            (run.report)(Event::Progress {
                done: index + 1,
                total: files.len(),
            });
            if !options.join {
                let base = naming::output_base(&name);
                let mut all = std::mem::take(&mut closed_in_file);
                all.extend(std::mem::take(&mut tracks).into_values());
                let labels: HashSet<&str> = all.iter().map(|t| t.label.as_str()).collect();
                let several = labels.len() > 1;
                for track in all {
                    let base = if several {
                        format!("{base}_{}", naming::sanitize(&track.label))
                    } else {
                        base.clone()
                    };
                    run.finalize(track, Some(base))?;
                }
            }
        }
        for track in std::mem::take(&mut tracks).into_values() {
            run.finalize(track, None)?;
        }
        Ok(())
    };

    // Whatever work() leaves unfinished is removed when the tracks are dropped.
    work().inspect_err(|e| {
        if e.is::<Cancelled>() {
            let kept = run.outputs.len();
            if kept > 0 {
                run.say(&format!("Cancelled. {kept} finished video(s) were kept."));
            }
        }
    })?;

    let manifest = write_manifest(&options.out_dir, &mut run.rows)?;
    run.say(&format!(
        "Done. {} video(s) written, {} failed, {} empty.",
        run.converted, run.failed, run.empty
    ));
    run.say(&format!("Manifest: {}", manifest.display()));
    Ok(Summary {
        rows: run.rows,
        outputs: run.outputs,
        manifest,
        converted: run.converted,
        failed: run.failed,
        empty: run.empty,
    })
}

fn csv_field(text: &str) -> String {
    if text.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", text.replace('"', "\"\""))
    } else {
        text.to_string()
    }
}

fn manifest_text(rows: &[Row]) -> String {
    let mut text = String::from("Camera,Start UTC,End UTC,Duration,Filename,Status\n");
    for row in rows {
        let time = |t: Option<u64>| t.map(timeutil::display).unwrap_or_default();
        let duration = match (row.start, row.end) {
            (Some(start), Some(end)) => format!("{:.1}s", end.saturating_sub(start) as f64 / 1e9),
            _ => String::new(),
        };
        let fields = [
            &row.camera,
            &time(row.start),
            &time(row.end),
            &duration,
            &row.file_name,
            &row.status,
        ];
        text.push_str(&fields.map(|f| csv_field(f)).join(","));
        text.push('\n');
    }
    text
}

fn write_manifest(out_dir: &Path, rows: &mut [Row]) -> Result<PathBuf> {
    rows.sort_by(|a, b| {
        (&a.camera, a.start, &a.file_name).cmp(&(&b.camera, b.start, &b.file_name))
    });
    let path = out_dir.join(MANIFEST_NAME);
    let partial = out_dir.join(format!(".{MANIFEST_NAME}.partial"));
    std::fs::write(&partial, manifest_text(rows))
        .with_context(|| format!("cannot write {}", path.display()))?;
    std::fs::rename(&partial, &path).with_context(|| format!("cannot write {}", path.display()))?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manifest_lists_videos_and_problems() {
        let rows = [
            Row {
                camera: "camera2_thermal".into(),
                start: Some(1_767_323_045_000_000_000),
                end: Some(1_767_323_104_500_000_000),
                file_name: "camera2_thermal_2026-01-02T03-04-05Z.mp4".into(),
                status: "OK (a source file was cut off)".into(),
            },
            Row {
                camera: String::new(),
                start: None,
                end: None,
                file_name: String::new(),
                status: "EMPTY - a,b has \"no\" video".into(),
            },
        ];
        assert_eq!(
            manifest_text(&rows),
            "Camera,Start UTC,End UTC,Duration,Filename,Status\n\
             camera2_thermal,2026-01-02 03:04:05,2026-01-02 03:05:04,59.5s,camera2_thermal_2026-01-02T03-04-05Z.mp4,OK (a source file was cut off)\n\
             ,,,,,\"EMPTY - a,b has \"\"no\"\" video\"\n"
        );
    }

    #[test]
    fn recordings_are_found_in_folders_and_ordered_by_folder_then_name() {
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("b");
        std::fs::create_dir(&sub).unwrap();
        for name in [
            "cam2_1.mcap",
            "cam1_2.MCAP",
            "cam1_1.mcap",
            "notes.txt",
            "b/cam1_0.mcap",
        ] {
            std::fs::write(dir.path().join(name), b"").unwrap();
        }
        let found = find_recordings(&[dir.path().to_path_buf()]).unwrap();
        let names: Vec<_> = found
            .iter()
            .map(|p| {
                p.strip_prefix(dir.path())
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/")
            })
            .collect();
        assert_eq!(
            names,
            ["cam1_1.mcap", "cam1_2.MCAP", "cam2_1.mcap", "b/cam1_0.mcap"]
        );
    }

    #[test]
    fn nothing_to_convert_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        assert!(find_recordings(&[dir.path().to_path_buf()]).is_err());
        assert!(find_recordings(&[dir.path().join("missing.mcap")]).is_err());
    }

    #[test]
    fn a_file_that_is_not_a_recording_is_reported_not_fatal() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("broken.mcap");
        std::fs::write(&input, b"this is not an mcap file").unwrap();
        let options = Options {
            out_dir: dir.path().join("out"),
            join: true,
            start: None,
            end: None,
            split_bytes: None,
        };
        let summary = convert(&[input], &options, &mut |_| {}, &AtomicBool::new(false)).unwrap();
        assert_eq!((summary.converted, summary.failed), (0, 1));
        assert!(summary.rows[0].status.starts_with("FAILED - broken.mcap"));
        assert!(summary.manifest.exists());
    }

    // The rules below run against a recorder instead of the real MP4 writer, so they need
    // no real video. A keyframe here is the bytes of an SPS, a PPS and an IDR unit; its
    // second SPS byte stands for the picture width.
    use foxglove_protos::foxglove::CompressedVideo::CompressedVideo;
    use protobuf::Message as _;
    use std::cell::RefCell;
    use std::rc::Rc;

    const S: u64 = 1_000_000_000;
    const T0: u64 = 1_700_000_000 * S;
    const FRAME: u64 = S / 10;
    /// A width the recorder reports as a stream that reorders frames.
    const REORDERING: u8 = 255;

    fn keyframe(width: u8) -> Vec<u8> {
        vec![0, 0, 1, 0x67, width, 1, 0, 0, 1, 0x68, 2, 0, 0, 1, 0x65, 9]
    }

    fn delta() -> Vec<u8> {
        vec![0, 0, 1, 0x41, 9]
    }

    /// A frame to put in a recording: topic, recorded time, bytes.
    type Recorded = (&'static str, u64, Vec<u8>);

    /// `count` frames of one camera, every fourth a keyframe, one tenth of a second apart.
    fn burst(topic: &'static str, start: u64, count: u64, width: u8) -> Vec<Recorded> {
        (0..count)
            .map(|i| {
                let data = if i % 4 == 0 { keyframe(width) } else { delta() };
                (topic, start + i * FRAME, data)
            })
            .collect()
    }

    fn recording_bytes(frames: &[Recorded]) -> Vec<u8> {
        let mut bytes = Vec::new();
        let mut writer = mcap::WriteOptions::new()
            .compression(None)
            .chunk_size(None)
            .create(std::io::Cursor::new(&mut bytes))
            .unwrap();
        let schema = writer
            .add_schema("foxglove.CompressedVideo", "protobuf", &[])
            .unwrap();
        let mut channels = BTreeMap::new();
        for (sequence, (topic, time, data)) in frames.iter().enumerate() {
            let channel = *channels.entry(*topic).or_insert_with(|| {
                writer
                    .add_channel(schema, topic, "protobuf", &Default::default())
                    .unwrap()
            });
            let mut message = CompressedVideo::new();
            message.data = data.clone();
            message.format = "h264".into();
            let header = mcap::records::MessageHeader {
                channel_id: channel,
                sequence: sequence as u32,
                log_time: *time,
                publish_time: *time,
            };
            writer
                .write_to_known_channel(&header, &message.write_to_bytes().unwrap())
                .unwrap();
        }
        writer.finish().unwrap();
        drop(writer);
        bytes
    }

    fn write_recording(dir: &Path, name: &str, frames: &[Recorded]) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, recording_bytes(frames)).unwrap();
        path
    }

    /// What the recorder saw of one video.
    #[derive(Debug)]
    struct Video {
        width: u32,
        /// Time and keyframe flag of every frame written.
        frames: Vec<(u64, bool)>,
        finished: bool,
    }

    #[derive(Default)]
    struct Recorder {
        videos: Rc<RefCell<Vec<Video>>>,
        /// Make the n-th frame written (counting from 1, across all videos) fail.
        fail_write: Option<usize>,
        fail_finish: bool,
        writes: Rc<RefCell<usize>>,
    }

    struct RecordedFile {
        videos: Rc<RefCell<Vec<Video>>>,
        index: usize,
        bytes: u64,
        fail_write: Option<usize>,
        fail_finish: bool,
        writes: Rc<RefCell<usize>>,
    }

    impl Backend for Recorder {
        fn probe(&self, keyframe: &[u8]) -> Result<VideoInfo> {
            let sets = h264::parameter_sets(keyframe).unwrap();
            let width = sets[5];
            Ok(VideoInfo {
                width: u32::from(width),
                height: 1,
                reorders_frames: width == REORDERING,
            })
        }

        fn create(
            &self,
            path: &Path,
            _parameter_sets: &[u8],
            info: &VideoInfo,
            _start: u64,
        ) -> Result<Box<dyn Sink>> {
            let index = self.videos.borrow().len();
            // A file with this video's number in it tells one run's video from another's.
            std::fs::write(path, format!("video {index}"))?;
            self.videos.borrow_mut().push(Video {
                width: info.width,
                frames: Vec::new(),
                finished: false,
            });
            Ok(Box::new(RecordedFile {
                videos: self.videos.clone(),
                index,
                bytes: 0,
                fail_write: self.fail_write,
                fail_finish: self.fail_finish,
                writes: self.writes.clone(),
            }))
        }
    }

    impl Sink for RecordedFile {
        fn write(&mut self, time: u64, frame: &[u8], keyframe: bool) -> Result<()> {
            *self.writes.borrow_mut() += 1;
            if self.fail_write == Some(*self.writes.borrow()) {
                bail!("the disk is full");
            }
            self.bytes += frame.len() as u64;
            self.videos.borrow_mut()[self.index]
                .frames
                .push((time, keyframe));
            Ok(())
        }

        fn frames(&self) -> u64 {
            self.videos.borrow()[self.index].frames.len() as u64
        }

        fn bytes(&self) -> u64 {
            self.bytes
        }

        fn finish(self: Box<Self>, _frame_spacing_ns: u64) -> Result<()> {
            if self.fail_finish {
                bail!("the disk is full");
            }
            self.videos.borrow_mut()[self.index].finished = true;
            Ok(())
        }
    }

    fn options(out: &Path) -> Options {
        Options {
            out_dir: out.to_path_buf(),
            join: true,
            start: None,
            end: None,
            split_bytes: None,
        }
    }

    fn run(recorder: &Recorder, inputs: &[PathBuf], options: &Options) -> Result<Summary> {
        convert_with(
            recorder,
            inputs,
            options,
            &mut |_| {},
            &AtomicBool::new(false),
        )
    }

    /// Names of the files in a folder, hidden ones included, manifest left out.
    fn files_in(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
            .filter(|n| !n.contains("manifest"))
            .collect();
        names.sort();
        names
    }

    fn times(video: &Video) -> Vec<u64> {
        video.frames.iter().map(|f| f.0).collect()
    }

    #[test]
    fn a_short_break_stays_in_the_video_as_a_pause() {
        let dir = tempfile::tempdir().unwrap();
        let mut frames = burst("front_video", T0, 4, 1);
        frames.extend(burst("front_video", T0 + 2 * 60 * S, 4, 1));
        let input = write_recording(dir.path(), "a.mcap", &frames);
        let recorder = Recorder::default();
        let summary = run(&recorder, &[input], &options(&dir.path().join("out"))).unwrap();
        let videos = recorder.videos.borrow();
        assert_eq!((summary.converted, videos.len()), (1, 1));
        assert_eq!(times(&videos[0]).len(), 8);
        assert_eq!(
            times(&videos[0])[4] - times(&videos[0])[3],
            2 * 60 * S - 3 * FRAME
        );
    }

    #[test]
    fn a_long_break_starts_a_new_video() {
        let dir = tempfile::tempdir().unwrap();
        let mut frames = burst("front_video", T0, 4, 1);
        frames.extend(burst("front_video", T0 + 6 * 60 * S, 4, 1));
        let input = write_recording(dir.path(), "a.mcap", &frames);
        let recorder = Recorder::default();
        let summary = run(&recorder, &[input], &options(&dir.path().join("out"))).unwrap();
        assert_eq!((summary.converted, summary.rows.len()), (2, 2));
        let videos = recorder.videos.borrow();
        assert!(videos.iter().all(|v| v.finished && v.frames.len() == 4));
    }

    #[test]
    fn when_the_recorded_clock_jumps_back_the_video_carries_on() {
        let dir = tempfile::tempdir().unwrap();
        let mut frames = burst("front_video", T0, 4, 1);
        frames.extend(burst("front_video", T0 - 60 * S, 4, 1));
        let input = write_recording(dir.path(), "a.mcap", &frames);
        let recorder = Recorder::default();
        run(&recorder, &[input], &options(&dir.path().join("out"))).unwrap();
        let videos = recorder.videos.borrow();
        assert_eq!(videos.len(), 1);
        let at = times(&videos[0]);
        assert_eq!(at.len(), 8);
        // The first frame after the jump follows the last one by a normal frame spacing,
        // and nothing runs backwards.
        assert_eq!(at[4] - at[3], FRAME);
        assert!(at.windows(2).all(|w| w[1] > w[0]));
    }

    #[test]
    fn frames_before_the_first_keyframe_are_left_out_and_counted() {
        let dir = tempfile::tempdir().unwrap();
        let mut frames = vec![
            ("front_video", T0, delta()),
            ("front_video", T0 + FRAME, delta()),
        ];
        frames.extend(burst("front_video", T0 + 2 * FRAME, 3, 1));
        let input = write_recording(dir.path(), "a.mcap", &frames);
        let recorder = Recorder::default();
        let summary = run(&recorder, &[input], &options(&dir.path().join("out"))).unwrap();
        assert_eq!(recorder.videos.borrow()[0].frames.len(), 3);
        assert_eq!(
            summary.rows[0].status,
            "OK (2 frames left out: no keyframe before them)"
        );
        assert!(std::fs::read_to_string(&summary.manifest)
            .unwrap()
            .contains("2 frames left out"));
    }

    #[test]
    fn only_frames_inside_the_time_window_are_kept() {
        let dir = tempfile::tempdir().unwrap();
        let input = write_recording(dir.path(), "a.mcap", &burst("front_video", T0, 12, 1));
        let recorder = Recorder::default();
        let options = Options {
            // Frames 4 to 7; frame 4 is a keyframe.
            start: Some(T0 + 4 * FRAME),
            end: Some(T0 + 7 * FRAME),
            ..options(&dir.path().join("out"))
        };
        run(&recorder, &[input], &options).unwrap();
        let videos = recorder.videos.borrow();
        assert_eq!(
            times(&videos[0]),
            (4..8).map(|i| T0 + i * FRAME).collect::<Vec<_>>()
        );
    }

    #[test]
    fn a_range_that_starts_between_keyframes_begins_at_the_keyframe_before() {
        let dir = tempfile::tempdir().unwrap();
        let input = write_recording(dir.path(), "a.mcap", &burst("front_video", T0, 12, 1));
        let recorder = Recorder::default();
        let options = Options {
            // Frame 5 builds on frame 4, the keyframe before it.
            start: Some(T0 + 5 * FRAME),
            end: Some(T0 + 7 * FRAME),
            ..options(&dir.path().join("out"))
        };
        let summary = run(&recorder, &[input], &options).unwrap();
        let videos = recorder.videos.borrow();
        assert_eq!(
            times(&videos[0]),
            (4..8).map(|i| T0 + i * FRAME).collect::<Vec<_>>()
        );
        assert_eq!(summary.rows[0].status, "OK", "nothing was left out");
    }

    #[test]
    fn a_video_is_split_before_it_passes_the_size_limit() {
        let dir = tempfile::tempdir().unwrap();
        let input = write_recording(dir.path(), "a.mcap", &burst("front_video", T0, 9, 1));
        let recorder = Recorder::default();
        // A group of a keyframe and three others is 16 + 3 * 5 = 31 bytes.
        let options = Options {
            split_bytes: Some(40),
            ..options(&dir.path().join("out"))
        };
        let summary = run(&recorder, &[input], &options).unwrap();
        let counts: Vec<_> = recorder
            .videos
            .borrow()
            .iter()
            .map(|v| v.frames.len())
            .collect();
        assert_eq!(counts, [4, 4, 1]);
        let names: Vec<_> = summary.rows.iter().map(|r| r.file_name.as_str()).collect();
        assert!(names[0].ends_with("_part01.mp4") && names[2].ends_with("_part03.mp4"));
    }

    #[test]
    fn a_cut_off_recording_keeps_every_complete_frame() {
        let dir = tempfile::tempdir().unwrap();
        let frames = burst("front_video", T0, 6, 1);
        let bytes = recording_bytes(&frames);
        let mut last = 0;
        reader::read_video_in(&bytes, |f| {
            last = f.position.unwrap() as usize;
            Ok(())
        })
        .unwrap();
        let input = dir.path().join("a.mcap");
        std::fs::write(&input, &bytes[..last + 2]).unwrap();
        let recorder = Recorder::default();
        let summary = run(&recorder, &[input], &options(&dir.path().join("out"))).unwrap();
        assert_eq!(recorder.videos.borrow()[0].frames.len(), 5);
        assert_eq!(summary.rows[0].status, "OK (a source file was cut off)");
    }

    #[test]
    fn cancelling_removes_unfinished_files_and_keeps_finished_videos() {
        let dir = tempfile::tempdir().unwrap();
        let first = write_recording(dir.path(), "a_1.mcap", &burst("front_video", T0, 4, 1));
        let second = write_recording(dir.path(), "a_2.mcap", &burst("front_video", T0 + S, 4, 1));
        let out = dir.path().join("out");
        let cancel = AtomicBool::new(false);
        let recorder = Recorder::default();
        let options = Options {
            join: false,
            ..options(&out)
        };
        // Cancel once the first recording has been read; the second is read half-way.
        let result = convert_with(
            &recorder,
            &[first, second],
            &options,
            &mut |event| {
                if let Event::Progress { done: 1, .. } = event {
                    cancel.store(true, Ordering::Relaxed);
                }
            },
            &cancel,
        );
        assert!(result.unwrap_err().is::<Cancelled>());
        assert_eq!(files_in(&out), ["a_1.mp4"]);
    }

    #[test]
    fn a_write_failure_leaves_no_partial_files_of_any_camera() {
        let dir = tempfile::tempdir().unwrap();
        let mut frames = burst("front_video", T0, 4, 1);
        frames.extend(burst("back_video", T0, 4, 1));
        let input = write_recording(dir.path(), "a.mcap", &frames);
        let out = dir.path().join("out");
        let recorder = Recorder {
            fail_write: Some(6),
            ..Recorder::default()
        };
        let error = run(&recorder, &[input], &options(&out)).unwrap_err();
        assert!(format!("{error:#}").contains("disk is full"));
        assert_eq!(files_in(&out), Vec::<String>::new());
    }

    #[test]
    fn a_failure_while_closing_a_video_leaves_no_partial_files() {
        let dir = tempfile::tempdir().unwrap();
        let mut frames = burst("front_video", T0, 4, 1);
        frames.extend(burst("back_video", T0, 4, 1));
        let input = write_recording(dir.path(), "a.mcap", &frames);
        let out = dir.path().join("out");
        let recorder = Recorder {
            fail_finish: true,
            ..Recorder::default()
        };
        assert!(run(&recorder, &[input], &options(&out)).is_err());
        assert_eq!(files_in(&out), Vec::<String>::new());
    }

    #[test]
    fn converting_again_never_overwrites_an_earlier_video() {
        let dir = tempfile::tempdir().unwrap();
        let input = write_recording(dir.path(), "a.mcap", &burst("front_video", T0, 4, 1));
        let out = dir.path().join("out");
        let recorder = Recorder::default();
        let first = run(&recorder, std::slice::from_ref(&input), &options(&out)).unwrap();
        let second = run(&recorder, &[input], &options(&out)).unwrap();
        let (a, b) = (&first.rows[0].file_name, &second.rows[0].file_name);
        assert_eq!(b, &a.replace(".mp4", "_2.mp4"));
        assert_eq!(std::fs::read_to_string(out.join(a)).unwrap(), "video 0");
        assert_eq!(std::fs::read_to_string(out.join(b)).unwrap(), "video 1");
    }

    #[test]
    fn names_that_differ_only_in_case_do_not_share_a_file() {
        let dir = tempfile::tempdir().unwrap();
        let mut frames = burst("Front_video", T0, 4, 1);
        frames.extend(burst("front_video", T0, 4, 1));
        let input = write_recording(dir.path(), "a.mcap", &frames);
        let out = dir.path().join("out");
        let summary = run(&Recorder::default(), &[input], &options(&out)).unwrap();
        let mut names: Vec<_> = summary
            .rows
            .iter()
            .map(|r| r.file_name.to_lowercase())
            .collect();
        names.sort();
        names.dedup();
        assert_eq!(names.len(), 2);
        assert_eq!(files_in(&out).len(), 2);
    }

    #[test]
    fn a_camera_that_restarts_with_other_settings_starts_a_new_video() {
        let dir = tempfile::tempdir().unwrap();
        let mut frames = burst("front_video", T0, 4, 10);
        frames.extend(burst("front_video", T0 + 4 * FRAME, 4, 20));
        let input = write_recording(dir.path(), "a.mcap", &frames);
        let recorder = Recorder::default();
        let summary = run(&recorder, &[input], &options(&dir.path().join("out"))).unwrap();
        let widths: Vec<_> = recorder.videos.borrow().iter().map(|v| v.width).collect();
        assert_eq!(widths, [10, 20]);
        assert!(summary.rows[0].file_name.ends_with("_part01.mp4"));
    }

    #[test]
    fn a_stream_with_reordered_frames_is_refused_with_a_plain_message() {
        let dir = tempfile::tempdir().unwrap();
        let input = write_recording(
            dir.path(),
            "a.mcap",
            &burst("front_video", T0, 4, REORDERING),
        );
        let out = dir.path().join("out");
        let summary = run(&Recorder::default(), &[input], &options(&out)).unwrap();
        assert_eq!(summary.failed, 1);
        assert_eq!(
            summary.rows[0].status,
            "FAILED - video with reordered frames is not supported"
        );
        assert_eq!(files_in(&out), Vec::<String>::new());
    }

    #[test]
    fn times_at_the_end_of_the_range_do_not_wrap_around() {
        let dir = tempfile::tempdir().unwrap();
        let start = u64::MAX - 10 * FRAME;
        let input = write_recording(dir.path(), "a.mcap", &burst("front_video", start, 4, 1));
        let recorder = Recorder::default();
        run(&recorder, &[input], &options(&dir.path().join("out"))).unwrap();
        let videos = recorder.videos.borrow();
        assert_eq!(
            times(&videos[0]),
            (0..4).map(|i| start + i * FRAME).collect::<Vec<_>>()
        );
    }

    #[test]
    fn a_clock_jump_that_cannot_be_followed_is_reported_and_keeps_what_came_before() {
        let dir = tempfile::tempdir().unwrap();
        let mut frames = burst("front_video", u64::MAX - 3 * FRAME, 4, 1);
        frames.extend(burst("front_video", T0, 4, 1));
        let input = write_recording(dir.path(), "a.mcap", &frames);
        let recorder = Recorder::default();
        let summary = run(&recorder, &[input], &options(&dir.path().join("out"))).unwrap();
        assert_eq!((summary.converted, summary.failed), (1, 1));
        assert!(summary
            .rows
            .iter()
            .any(|r| r.status.starts_with("FAILED - the recorded times")));
        assert_eq!(recorder.videos.borrow()[0].frames.len(), 4);
    }

    #[test]
    fn one_video_per_file_names_every_camera_alike_and_keeps_full_labels() {
        let dir = tempfile::tempdir().unwrap();
        // Both cameras break for ten minutes; the back camera's topic ends twice in _video.
        let mut frames = burst("front_video", T0, 4, 1);
        frames.extend(burst("front_video", T0 + 10 * 60 * S, 4, 1));
        frames.extend(burst("back_video_video", T0, 4, 1));
        frames.extend(burst("back_video_video", T0 + 10 * 60 * S, 4, 1));
        let input = write_recording(dir.path(), "cam_2026-01-02T03-04-05Z.mcap", &frames);
        let out = dir.path().join("out");
        let options = Options {
            join: false,
            ..options(&out)
        };
        let summary = run(&Recorder::default(), &[input], &options).unwrap();
        let mut names: Vec<_> = summary.rows.iter().map(|r| r.file_name.as_str()).collect();
        names.sort();
        assert_eq!(
            names,
            [
                "cam_2026-01-02T03-04-05Z_back_video.mp4",
                "cam_2026-01-02T03-04-05Z_back_video_2.mp4",
                "cam_2026-01-02T03-04-05Z_front.mp4",
                "cam_2026-01-02T03-04-05Z_front_2.mp4",
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_folder_that_cannot_be_read_is_skipped_and_reported() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("ok")).unwrap();
        std::fs::write(dir.path().join("ok/a.mcap"), b"").unwrap();
        let locked = dir.path().join("System Volume Information");
        std::fs::create_dir(&locked).unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        // Running as a user who can read it anyway proves nothing.
        if std::fs::read_dir(&locked).is_ok() {
            return;
        }
        let scan = scan_recordings(&[dir.path().to_path_buf()]).unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(scan.recordings, [dir.path().join("ok/a.mcap")]);
        assert_eq!(scan.skipped.len(), 1);
        assert!(scan.skipped[0].contains("System Volume Information"));
        // The old entry point keeps working.
        assert_eq!(
            find_recordings(&[dir.path().to_path_buf()]).unwrap().len(),
            1
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_link_back_to_a_parent_folder_does_not_loop_and_linked_recordings_are_found() {
        let dir = tempfile::tempdir().unwrap();
        let ok = dir.path().join("ok");
        std::fs::create_dir(&ok).unwrap();
        std::fs::write(ok.join("a.mcap"), b"").unwrap();
        std::os::unix::fs::symlink(dir.path(), ok.join("back")).unwrap();
        std::os::unix::fs::symlink(ok.join("a.mcap"), dir.path().join("link.mcap")).unwrap();
        let scan = scan_recordings(&[dir.path().to_path_buf()]).unwrap();
        let mut names: Vec<_> = scan
            .recordings
            .iter()
            .map(|p| p.strip_prefix(dir.path()).unwrap().to_path_buf())
            .collect();
        names.sort();
        assert_eq!(
            names,
            [PathBuf::from("link.mcap"), PathBuf::from("ok/a.mcap")]
        );
        assert!(scan.skipped.is_empty());
    }

    #[test]
    fn videos_are_listed_only_for_the_viewer_and_only_where_no_recordings_are() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for sub in ["with_recordings/mp4", "only_videos", "named"] {
            std::fs::create_dir_all(root.join(sub)).unwrap();
        }
        for name in [
            "with_recordings/a.mcap",
            "with_recordings/mp4/a.mp4",
            "only_videos/b.MP4",
            "named/c.mp4",
        ] {
            std::fs::write(root.join(name), b"").unwrap();
        }
        let relative = |paths: &[PathBuf]| -> Vec<String> {
            paths
                .iter()
                .map(|p| {
                    p.strip_prefix(root)
                        .unwrap()
                        .to_string_lossy()
                        .replace('\\', "/")
                })
                .collect()
        };
        let both = [root.join("with_recordings"), root.join("only_videos")];
        let scan = scan_media(&both).unwrap();
        assert_eq!(relative(&scan.recordings), ["with_recordings/a.mcap"]);
        assert_eq!(relative(&scan.videos), ["only_videos/b.MP4"]);
        // The converter's list does not change.
        let scan = scan_recordings(&both).unwrap();
        assert_eq!(relative(&scan.recordings), ["with_recordings/a.mcap"]);
        assert!(scan.videos.is_empty());
        // A video named directly is always opened, even beside recordings.
        let direct = [
            root.join("with_recordings/a.mcap"),
            root.join("with_recordings/mp4/a.mp4"),
        ];
        let scan = scan_media(&direct).unwrap();
        assert_eq!(relative(&scan.videos), ["with_recordings/mp4/a.mp4"]);
        assert!(require_media(scan_media(&[root.join("named")]).unwrap()).is_ok());
    }
}
