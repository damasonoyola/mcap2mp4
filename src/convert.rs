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

/// Returned by [`convert`] when the cancel flag was set. Nothing partial is left behind.
#[derive(Debug)]
pub struct Cancelled;

impl fmt::Display for Cancelled {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("cancelled")
    }
}

impl std::error::Error for Cancelled {}

/// Lists the recordings named by `inputs` (files, or folders searched for `.mcap` files),
/// ordered by folder and then file name, which is time order for a camera's files.
pub fn find_recordings(inputs: &[PathBuf]) -> Result<Vec<PathBuf>> {
    fn walk(dir: &Path, found: &mut Vec<PathBuf>) -> Result<()> {
        let entries =
            std::fs::read_dir(dir).with_context(|| format!("cannot open {}", dir.display()))?;
        for entry in entries {
            let path = entry?.path();
            if path.is_dir() {
                walk(&path, found)?;
            } else if path
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("mcap"))
            {
                found.push(path);
            }
        }
        Ok(())
    }

    let mut found = Vec::new();
    for input in inputs {
        if input.is_dir() {
            walk(input, &mut found)?;
        } else if input.exists() {
            found.push(input.clone());
        } else {
            bail!("{} does not exist", input.display());
        }
    }
    found.sort_by(|a, b| (a.parent(), a.file_name()).cmp(&(b.parent(), b.file_name())));
    found.dedup();
    if found.is_empty() {
        bail!("no .mcap recordings found");
    }
    Ok(found)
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
}

/// The video being built for one camera.
struct Track {
    label: String,
    /// Makes this track's temporary file names unique within a run.
    id: usize,
    setup: Option<(Vec<u8>, VideoInfo)>,
    writer: Option<Mp4Writer>,
    current: Option<Part>,
    parts: Vec<Part>,
    needs_keyframe: bool,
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
    /// Why this camera cannot be written at all.
    problem: Option<String>,
}

impl Track {
    fn new(topic: &str, id: usize) -> Self {
        Self {
            label: naming::camera_label(topic).to_string(),
            id,
            setup: None,
            writer: None,
            current: None,
            parts: Vec::new(),
            needs_keyframe: true,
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
            Some(last) if writing && Self::in_range(options, frame) => {
                frame.log_time > last + MAX_PAUSE_NS
            }
            _ => false,
        }
    }

    /// A fresh track for the same camera, for the recording that follows a break.
    fn successor(&self, id: usize) -> Self {
        Self {
            setup: self.setup.clone(),
            problem: self.problem.clone(),
            ..Self::new(&self.label, id)
        }
    }

    fn feed(&mut self, options: &Options, frame: &Frame) -> Result<()> {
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
        if !Self::in_range(options, frame) {
            return Ok(());
        }
        self.in_range += 1;
        if let Some(last) = self.last {
            if frame.log_time + GAP_NS < last {
                // The recorded clock jumped back (a clock correction, or files from two
                // sessions). The video carries on right after the previous frame, and
                // from here its clock runs ahead of the recorded one by the jump.
                self.shift += last - frame.log_time + self.step;
                self.needs_keyframe = true;
            } else if frame.log_time > last + GAP_NS {
                self.needs_keyframe = true;
            } else if frame.log_time > last {
                self.step = frame.log_time - last;
            }
        }
        self.last = Some(frame.log_time);

        let keyframe = h264::is_keyframe(frame.data);
        if keyframe && self.setup.is_none() {
            if let Some(parameter_sets) = h264::parameter_sets(frame.data) {
                match mp4out::probe(frame.data) {
                    Ok(info) => self.setup = Some((parameter_sets, info)),
                    Err(e) => {
                        self.problem = Some(format!("{e:#}"));
                        return Ok(());
                    }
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
            if writer.frames() > 0 && writer.bytes() + frame.data.len() as u64 > limit {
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
            self.writer = Some(Mp4Writer::create(&path, parameter_sets, info)?);
            self.current = Some(Part {
                path,
                first: frame.log_time,
                earliest: frame.log_time,
                latest: frame.log_time,
                frames: 0,
            });
        }
        self.writer
            .as_mut()
            .expect("writer was just opened")
            .write(frame.log_time + self.shift, frame.data, keyframe)?;
        let part = self
            .current
            .as_mut()
            .expect("a part is open while a writer is");
        part.earliest = part.earliest.min(frame.log_time);
        part.latest = part.latest.max(frame.log_time);
        part.frames += 1;
        Ok(())
    }

    fn close_part(&mut self) -> Result<()> {
        if let Some(writer) = self.writer.take() {
            writer.finish()?;
            self.parts.extend(self.current.take());
        }
        Ok(())
    }

    /// Removes everything this track wrote. Used when the run fails or is cancelled.
    fn abandon(&mut self) {
        self.writer = None;
        for part in self.current.take().iter().chain(&self.parts) {
            let _ = std::fs::remove_file(&part.path);
        }
        self.parts.clear();
    }
}

struct Run<'a> {
    options: &'a Options,
    report: &'a mut dyn FnMut(Event),
    rows: Vec<Row>,
    outputs: Vec<PathBuf>,
    used_names: HashSet<String>,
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

    /// Completes a camera's video and gives its temporary files their final names.
    /// `base` is the name without extension when the recording's name decides it;
    /// otherwise the name is the camera plus the time of its first frame.
    fn finalize(&mut self, mut track: Track, base: Option<String>) -> Result<()> {
        track.close_part()?;
        if let Some(problem) = track.problem.take() {
            self.failed += 1;
            self.problem(&track.label, format!("FAILED - {problem}"));
            return Ok(());
        }
        if track.parts.is_empty() {
            if track.in_range == 0 {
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
        let mut unique = base.clone();
        let mut n = 2;
        while !self.used_names.insert(unique.clone()) {
            unique = format!("{base}_{n}");
            n += 1;
        }
        let status = match track.cut_off_sources {
            0 => "OK".to_string(),
            1 => "OK (a source file was cut off)".to_string(),
            n => format!("OK ({n} source files were cut off)"),
        };
        let count = track.parts.len();
        for (i, part) in track.parts.drain(..).enumerate() {
            let file_name = if count == 1 {
                format!("{unique}.mp4")
            } else {
                format!("{unique}_part{:02}.mp4", i + 1)
            };
            let path = self.options.out_dir.join(&file_name);
            std::fs::rename(&part.path, &path)
                .with_context(|| format!("cannot write {}", path.display()))?;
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
        Ok(())
    }
}

/// Cameras are kept apart by folder as well as topic, so two recorders' files dropped
/// together are never joined into one video.
type TrackKey = (PathBuf, String);

/// Converts `inputs` (recordings, or folders of them) into MP4 files in the output folder
/// and writes a manifest listing them. `report` receives progress. Setting `cancel`
/// stops the run and removes unfinished files.
pub fn convert(
    inputs: &[PathBuf],
    options: &Options,
    report: &mut dyn FnMut(Event),
    cancel: &AtomicBool,
) -> Result<Summary> {
    let files = find_recordings(inputs)?;
    std::fs::create_dir_all(&options.out_dir)
        .with_context(|| format!("cannot create {}", options.out_dir.display()))?;

    let mut run = Run {
        options,
        report,
        rows: Vec::new(),
        outputs: Vec::new(),
        used_names: HashSet::new(),
        converted: 0,
        failed: 0,
        empty: 0,
    };
    run.say(&format!(
        "Converting {} recording(s) into {}",
        files.len(),
        options.out_dir.display()
    ));
    let mut tracks: BTreeMap<TrackKey, Track> = BTreeMap::new();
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
                        let finished = std::mem::replace(track, track.successor(next_id));
                        run.finalize(
                            finished,
                            (!options.join).then(|| naming::output_base(&name)),
                        )?;
                    }
                    track.feed(options, &frame)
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
                    for track in tracks.values_mut().filter(|t| t.touched) {
                        track.cut_off_sources += u32::from(read.cut_off.is_some());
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
                let several = tracks.len() > 1;
                for (_, track) in std::mem::take(&mut tracks) {
                    let base = if several {
                        format!("{base}_{}", naming::sanitize(&track.label))
                    } else {
                        base.clone()
                    };
                    run.finalize(track, Some(base))?;
                }
            }
        }
        for (_, track) in std::mem::take(&mut tracks) {
            run.finalize(track, None)?;
        }
        Ok(())
    };

    if let Err(e) = work() {
        for track in tracks.values_mut() {
            track.abandon();
        }
        return Err(e);
    }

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
}
