//! The window: a web page (`ui/`) shown in the system's web view, with the engine behind
//! it. The page asks for work through the commands here; nothing in it touches files.

use crate::convert::{self, Cancelled, Event, Options};
use crate::library::Library;
use crate::timeutil;
use anyhow::anyhow;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tauri::ipc::{Channel, Response};
use tauri::{Emitter, State};

const FFMPEG_LICENSE_TEXT: &str = include_str!("../licenses/FFmpeg-LGPL-2.1.txt");

#[derive(Default)]
struct Session {
    /// Recordings to list when the window opens.
    initial: Vec<PathBuf>,
    /// The recordings that are open, once they have been read.
    library: Mutex<Option<Arc<Library>>>,
    /// Stops the scan or conversion under way.
    cancel: Arc<AtomicBool>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Start {
    inputs: Vec<String>,
    /// Developer aids for looking at states that otherwise need clicks or another system:
    /// MCAP2MP4_CONVERT=1 converts as soon as the recordings are read, MCAP2MP4_SHOW opens
    /// a sheet (options, about), MCAP2MP4_SCHEME forces light or dark, MCAP2MP4_OS shows
    /// another system's look (macos, windows, linux).
    convert: bool,
    show: Option<String>,
    scheme: Option<String>,
    os: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CameraView {
    label: String,
    folder: String,
    files: usize,
    frames: u64,
    /// Recorded times as text (UTC), and the span between them in seconds.
    first: String,
    last: String,
    seconds: f64,
    bytes: u64,
    format: String,
    cut_off_files: usize,
    /// Codec description for decoding the thumbnail frame, when there is one.
    codec: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ScanView {
    recordings: usize,
    cameras: Vec<CameraView>,
    problems: Vec<String>,
    /// Where videos go unless another folder is chosen.
    default_out_dir: String,
    /// Earliest and latest recorded times across all cameras, as text (UTC) and as
    /// milliseconds since 1970.
    first: String,
    last: String,
    first_ms: f64,
    last_ms: f64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ConvertRequest {
    inputs: Vec<String>,
    out_dir: Option<String>,
    join: bool,
    split_gb: Option<f64>,
    start: Option<String>,
    end: Option<String>,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase", tag = "kind")]
enum JobEvent {
    Log { line: String },
    Progress { done: usize, total: usize },
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct VideoView {
    camera: String,
    file_name: String,
    path: String,
    bytes: u64,
    status: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct JobResult {
    cancelled: bool,
    out_dir: String,
    videos: Vec<VideoView>,
    /// What went wrong for recordings or cameras that produced no video.
    problems: Vec<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct About {
    version: &'static str,
    ffmpeg_build: String,
    ffmpeg_license: String,
    ffmpeg_license_text: &'static str,
}

fn paths(texts: &[String]) -> Vec<PathBuf> {
    texts.iter().map(PathBuf::from).collect()
}

fn text(path: &Path) -> String {
    path.display().to_string()
}

#[tauri::command]
fn start(session: State<Session>) -> Start {
    Start {
        inputs: session.initial.iter().map(|p| text(p)).collect(),
        convert: std::env::var_os("MCAP2MP4_CONVERT").is_some(),
        show: std::env::var("MCAP2MP4_SHOW").ok(),
        scheme: std::env::var("MCAP2MP4_SCHEME").ok(),
        os: std::env::var("MCAP2MP4_OS").ok(),
    }
}

/// Reads through the recordings and says which cameras they hold. Sends `scan-progress`
/// events (done, total) while it reads.
#[tauri::command(async)]
fn scan_recordings(
    app: tauri::AppHandle,
    session: State<Session>,
    inputs: Vec<String>,
) -> Result<ScanView, String> {
    let inputs = paths(&inputs);
    session.cancel.store(false, Ordering::Relaxed);
    let mut progress = |done: usize, total: usize| {
        let _ = app.emit("scan-progress", (done, total));
    };
    let library =
        Library::open(&inputs, &mut progress, &session.cancel).map_err(|e| format!("{e:#}"))?;
    let cameras: Vec<CameraView> = library
        .cameras
        .iter()
        .map(|camera| {
            let (first, last) = camera.span();
            CameraView {
                label: camera.label.clone(),
                folder: text(&camera.folder),
                files: camera.files,
                frames: camera.frames.len() as u64,
                first: timeutil::display(first),
                last: timeutil::display(last),
                seconds: (last - first) as f64 / 1e9,
                bytes: camera.bytes,
                format: camera.format.clone(),
                cut_off_files: camera.cut_off_files,
                codec: camera.codec.clone(),
            }
        })
        .collect();
    let first = library.cameras.iter().map(|c| c.span().0).min();
    let last = library.cameras.iter().map(|c| c.span().1).max();
    let view = ScanView {
        recordings: library.recordings,
        cameras,
        problems: library.problems.clone(),
        default_out_dir: text(&convert::default_out_dir(&inputs)),
        first: first.map(timeutil::display).unwrap_or_default(),
        last: last.map(timeutil::display).unwrap_or_default(),
        first_ms: first.unwrap_or(0) as f64 / 1e6,
        last_ms: last.unwrap_or(0) as f64 / 1e6,
    };
    *session.library.lock().unwrap() = Some(Arc::new(library));
    Ok(view)
}

fn library(session: &Session) -> Option<Arc<Library>> {
    session.library.lock().unwrap().clone()
}

/// The frame to draw a camera's thumbnail from, as raw bytes (empty if none).
#[tauri::command]
fn keyframe(session: State<Session>, camera: usize) -> Response {
    let picture = library(&session).and_then(|library| {
        let index = library.cameras.get(camera)?.first_picture?;
        library.frame(camera, index).map(<[u8]>::to_vec)
    });
    Response::new(picture.unwrap_or_default())
}

/// When each of a camera's frames is shown and which are keyframes: per frame, an f64 of
/// milliseconds since 1970 UTC and a byte that is 1 for a keyframe.
#[tauri::command]
fn camera_index(session: State<Session>, camera: usize) -> Response {
    let mut out = Vec::new();
    if let Some(library) = library(&session) {
        for frame in library.cameras.get(camera).map_or(&[][..], |c| &c.frames) {
            out.extend_from_slice(&(frame.time as f64 / 1e6).to_le_bytes());
            out.push(u8::from(frame.keyframe));
        }
    }
    Response::new(out)
}

/// A run of a camera's frames to play: a u32 count, then each frame as a u32 length and
/// its bytes.
#[tauri::command]
fn camera_frames(session: State<Session>, camera: usize, from: usize, count: usize) -> Response {
    let mut out = vec![0u8; 4];
    let mut sent = 0u32;
    if let Some(library) = library(&session) {
        for index in from..from.saturating_add(count) {
            let Some(frame) = library.frame(camera, index) else {
                break;
            };
            out.extend_from_slice(&(frame.len() as u32).to_le_bytes());
            out.extend_from_slice(frame);
            sent += 1;
        }
    }
    out[..4].copy_from_slice(&sent.to_le_bytes());
    Response::new(out)
}

#[tauri::command(async)]
fn convert_recordings(
    session: State<Session>,
    request: ConvertRequest,
    on_event: Channel<JobEvent>,
) -> Result<JobResult, String> {
    let inputs = paths(&request.inputs);
    let time = |text: &Option<String>| -> Result<Option<u64>, String> {
        match text.as_deref().map(str::trim) {
            None | Some("") => Ok(None),
            Some(text) => timeutil::parse(text)
                .map(Some)
                .map_err(|e| format!("{e:#}")),
        }
    };
    let options = Options {
        out_dir: request
            .out_dir
            .map(PathBuf::from)
            .unwrap_or_else(|| convert::default_out_dir(&inputs)),
        join: request.join,
        start: time(&request.start)?,
        end: time(&request.end)?,
        // The MP4's own index adds a little on top of the video, so aim lower.
        split_bytes: request
            .split_gb
            .filter(|gb| *gb > 0.0)
            .map(|gb| (gb * 1e9 * 0.98) as u64),
    };
    if let (Some(start), Some(end)) = (options.start, options.end) {
        if end <= start {
            return Err("the end time must be after the start time".into());
        }
    }
    session.cancel.store(false, Ordering::Relaxed);
    let mut report = |event: Event| {
        // The window may have closed; then there is nobody left to tell.
        let _ = on_event.send(match event {
            Event::Log(line) => JobEvent::Log {
                line: line.to_string(),
            },
            Event::Progress { done, total } => JobEvent::Progress { done, total },
        });
    };
    let out_dir = text(&options.out_dir);
    match convert::convert(&inputs, &options, &mut report, &session.cancel) {
        Ok(summary) => {
            let (written, failed): (Vec<_>, Vec<_>) = summary
                .rows
                .into_iter()
                .partition(|row| !row.file_name.is_empty());
            let videos = written
                .into_iter()
                .map(|row| {
                    let path = options.out_dir.join(&row.file_name);
                    VideoView {
                        bytes: std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0),
                        path: text(&path),
                        camera: row.camera,
                        file_name: row.file_name,
                        status: row.status,
                    }
                })
                .collect();
            let problems = failed
                .into_iter()
                .map(|row| {
                    if row.camera.is_empty() {
                        row.status
                    } else {
                        format!("{}: {}", row.camera, row.status)
                    }
                })
                .collect();
            Ok(JobResult {
                cancelled: false,
                out_dir,
                videos,
                problems,
            })
        }
        Err(e) if e.is::<Cancelled>() => Ok(JobResult {
            cancelled: true,
            out_dir,
            videos: Vec::new(),
            problems: Vec::new(),
        }),
        Err(e) => Err(format!("{e:#}")),
    }
}

/// Stops the scan or conversion under way.
#[tauri::command]
fn cancel(session: State<Session>) {
    session.cancel.store(true, Ordering::Relaxed);
}

/// Shows a file or folder in the system's file browser.
#[tauri::command]
fn reveal(path: String) {
    let path = Path::new(&path);
    let mut command = if cfg!(target_os = "macos") {
        let mut command = std::process::Command::new("open");
        if path.is_file() {
            command.arg("-R");
        }
        command
    } else if cfg!(target_os = "windows") {
        std::process::Command::new("explorer")
    } else {
        std::process::Command::new("xdg-open")
    };
    // Linux has no common way to select a file, so its folder is opened instead.
    let target = if cfg!(target_os = "linux") && path.is_file() {
        path.parent().unwrap_or(path)
    } else {
        path
    };
    // Nothing useful can be done if the file browser will not start.
    let _ = command.arg(target).spawn();
}

#[tauri::command]
fn about() -> About {
    use ffmpeg_next::ffi;
    let read = |text: *const std::os::raw::c_char| {
        if text.is_null() {
            return String::new();
        }
        // SAFETY: FFmpeg returns pointers to its own static, NUL-terminated strings.
        unsafe { std::ffi::CStr::from_ptr(text) }
            .to_string_lossy()
            .into_owned()
    };
    // SAFETY: plain getters with no preconditions.
    let (build, license) = unsafe { (read(ffi::av_version_info()), read(ffi::avcodec_license())) };
    About {
        version: env!("CARGO_PKG_VERSION"),
        ffmpeg_build: build,
        ffmpeg_license: license,
        ffmpeg_license_text: FFMPEG_LICENSE_TEXT,
    }
}

/// Developer aid: problems in the page's own code are printed where the program was started.
#[tauri::command]
fn page_error(message: String) {
    eprintln!("mcap2mp4 page: {message}");
}

/// Opens the window with `inputs` already listed and returns when it is closed.
pub fn run(inputs: Vec<PathBuf>) -> anyhow::Result<()> {
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .manage(Session {
            initial: inputs,
            ..Session::default()
        })
        .invoke_handler(tauri::generate_handler![
            start,
            scan_recordings,
            keyframe,
            camera_index,
            camera_frames,
            convert_recordings,
            cancel,
            reveal,
            about,
            page_error
        ])
        .run(tauri::generate_context!())
        .map_err(|e| anyhow!("cannot open the window: {e}"))
}
