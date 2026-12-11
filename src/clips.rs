//! Clips: parts of the recordings marked in the viewer, saved as videos. Each clip plays
//! from the frame its range starts at (see `Mp4Writer::play_from`). A camera's clips can
//! also be joined into one video, back to back, the time between them left out.

use crate::convert::{self, Event, Options, Row, Summary};
use crate::mp4in;
use crate::mp4out::{self, Mp4Writer};
use crate::reencode::Reencode;
use crate::video::Format;
use anyhow::{bail, Context, Result};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

/// Spacing given between two joined clips, and to the last frame, when a clip has a single
/// frame and so no spacing of its own.
const DEFAULT_STEP_NS: u64 = 100_000_000;

/// Saves each range (nanoseconds since 1970 UTC, start and end) of `inputs` as videos in
/// `out_dir`: one per camera and range, or with `join` one per camera holding all its
/// ranges in order. Writes one manifest for all of them.
pub fn save(
    inputs: &[PathBuf],
    ranges: &[(u64, u64)],
    out_dir: &Path,
    reencode: Option<Reencode>,
    join: bool,
    report: &mut dyn FnMut(Event),
    cancel: &AtomicBool,
) -> Result<Summary> {
    if ranges.is_empty() {
        bail!("no part is marked to save");
    }
    let mut ranges = ranges.to_vec();
    ranges.sort_unstable();
    let mut rows = Vec::new();
    let mut outputs = Vec::new();
    let (mut converted, mut failed, mut empty) = (0, 0, 0);
    for &(start, end) in &ranges {
        if end <= start {
            bail!("a clip must end after it starts");
        }
        let options = Options {
            out_dir: out_dir.to_path_buf(),
            join: true,
            start: Some(start),
            end: Some(end),
            split_bytes: None,
            reencode,
        };
        let summary = convert::convert(inputs, &options, report, cancel)?;
        rows.extend(summary.rows);
        outputs.extend(summary.outputs);
        converted += summary.converted;
        failed += summary.failed;
        empty += summary.empty;
    }
    if join && ranges.len() > 1 {
        (rows, outputs) = join_by_camera(rows, out_dir, report)?;
        converted = outputs.len();
    }
    // Each range's run wrote its own manifest; this one lists the whole save.
    let manifest = convert::write_manifest(out_dir, &mut rows)?;
    Ok(Summary {
        rows,
        outputs,
        manifest,
        converted,
        failed,
        empty,
    })
}

/// Joins each camera's clips, in time order, into one video. A camera whose clips cannot be
/// joined keeps them separate, with the reason in their status.
fn join_by_camera(
    rows: Vec<Row>,
    out_dir: &Path,
    report: &mut dyn FnMut(Event),
) -> Result<(Vec<Row>, Vec<PathBuf>)> {
    let mut kept = Vec::new();
    let mut by_camera: BTreeMap<String, Vec<Row>> = BTreeMap::new();
    for row in rows {
        if row.file_name.is_empty() {
            kept.push(row);
        } else {
            by_camera.entry(row.camera.clone()).or_default().push(row);
        }
    }
    let mut kept_outputs: Vec<PathBuf> = Vec::new();
    for (camera, mut clips) in by_camera {
        clips.sort_by_key(|row| row.start);
        let paths: Vec<PathBuf> = clips
            .iter()
            .map(|row| out_dir.join(&row.file_name))
            .collect();
        if clips.len() < 2 {
            kept_outputs.extend(paths);
            kept.extend(clips);
            continue;
        }
        let file_name = free_name(
            out_dir,
            &format!(
                "{}_{}_joined",
                crate::naming::sanitize(&camera),
                crate::timeutil::for_file_name(clips[0].start.unwrap_or(0))
            ),
        );
        let path = out_dir.join(&file_name);
        let partial = out_dir.join(format!(".{file_name}.partial"));
        match join_videos(&paths, &partial) {
            Ok(()) => {
                std::fs::rename(&partial, &path)
                    .with_context(|| format!("cannot write {}", path.display()))?;
                for clip in &paths {
                    let _ = std::fs::remove_file(clip);
                }
                report(Event::Log(&format!(
                    "    -> {file_name} ({} clips of {camera} joined)",
                    clips.len()
                )));
                let spans: Vec<String> = clips
                    .iter()
                    .map(|row| {
                        format!(
                            "{} to {}",
                            crate::timeutil::display(row.start.unwrap_or(0)),
                            crate::timeutil::display(row.end.unwrap_or(0))
                        )
                    })
                    .collect();
                kept.push(Row {
                    camera,
                    start: clips[0].start,
                    end: clips.last().and_then(|row| row.end),
                    file_name,
                    status: format!(
                        "OK (joined from {} clips: {})",
                        clips.len(),
                        spans.join(", ")
                    ),
                });
                kept_outputs.push(path);
            }
            Err(e) => {
                let _ = std::fs::remove_file(&partial);
                let why = format!("{e:#}");
                for row in &mut clips {
                    row.status = format!("{} (not joined: {why})", row.status);
                }
                kept_outputs.extend(paths);
                kept.extend(clips);
            }
        }
    }
    Ok((kept, kept_outputs))
}

/// `base.mp4`, or `base_2.mp4` and so on if that is taken.
fn free_name(out_dir: &Path, base: &str) -> String {
    let mut name = format!("{base}.mp4");
    let mut n = 2;
    while out_dir.join(&name).exists() {
        name = format!("{base}_{n}.mp4");
        n += 1;
    }
    name
}

/// The format of a stream whose keyframe carries these parameter sets. The two formats'
/// unit headers never mistake one for the other.
fn format_of(keyframe: &[u8]) -> Option<(Format, Vec<u8>)> {
    [Format::H264, Format::H265]
        .into_iter()
        .find_map(|format| format.parameter_sets(keyframe).map(|sets| (format, sets)))
}

/// Writes `videos` (one camera's clips, in time order) back to back into `out`. The first
/// plays from its start as it did; each later one follows one frame spacing after the one
/// before, from the keyframe it begins with (an MP4 can hide frames only at its start).
/// Fails if the clips' picture settings differ.
pub fn join_videos(videos: &[PathBuf], out: &Path) -> Result<()> {
    let start = mp4in::start_of(&videos[0])?;
    let mut writer: Option<(Mp4Writer, Vec<u8>, Format)> = None;
    // Added to a clip's frame times, so it follows the clip before.
    let mut offset: i128 = 0;
    let mut last: Option<i128> = None;
    let mut step: i128 = i128::from(DEFAULT_STEP_NS);
    for (index, video) in videos.iter().enumerate() {
        let mut first_frame = true;
        mp4in::read_mp4(video, |frame| {
            let time = i128::from(frame.time);
            if first_frame {
                first_frame = false;
                let Some((format, sets)) = format_of(frame.data) else {
                    bail!("{} does not start with a keyframe", video.display());
                };
                match &writer {
                    None => {
                        let info = mp4out::probe(format, frame.data)?;
                        let mut created =
                            Mp4Writer::create(out, &sets, &info, start.unwrap_or(frame.time))?;
                        if let Some(start) = start {
                            created.play_from(start);
                        }
                        writer = Some((created, sets, format));
                    }
                    Some((_, known, known_format)) => {
                        if (*known_format, known) != (format, &sets) {
                            bail!("the clips have different picture settings");
                        }
                    }
                }
                if index > 0 {
                    offset = last.expect("an earlier clip had frames") + step - time;
                }
            }
            let joined = time + offset;
            if let Some(previous) = last {
                if joined > previous {
                    step = (joined - previous).min(i128::from(u32::MAX));
                }
            }
            last = Some(joined);
            let (writer, _, _) = writer.as_mut().expect("made at the first frame");
            writer.write(joined.max(0) as u64, frame.data, frame.keyframe)
        })
        .with_context(|| format!("cannot read {}", video.display()))?;
    }
    let Some((writer, _, _)) = writer else {
        bail!("the clips hold no video");
    };
    writer.finish(step.max(1) as u64)
}
