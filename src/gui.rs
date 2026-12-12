//! The window: a web page (`ui/`) shown in the system's web view, with the engine behind
//! it. The page asks for work through the commands here; nothing in it touches files.

use crate::applog;
use crate::clips;
use crate::convert::{self, Cancelled, Event, Options};
use crate::library::Library;
use crate::places::{Decoding, Places, Settings};
use crate::reencode::{self, Codec, Reencode};
use crate::timeutil;
use anyhow::anyhow;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tauri::ipc::{Channel, Response};
use tauri::menu::{Menu, MenuItemBuilder, MenuItemKind, PredefinedMenuItem};
use tauri::{Emitter, Manager, State};
use tauri_plugin_dialog::{DialogExt, MessageDialogKind};

#[derive(Default)]
struct Session {
    /// Recordings to list when the window opens.
    initial: Vec<PathBuf>,
    /// The recordings that are open, once they have been read.
    library: Mutex<Option<Arc<Library>>>,
    /// Stops the scan or conversion under way.
    cancel: Arc<AtomicBool>,
    /// What the page may ask to have shown in the file browser.
    revealable: Mutex<Revealable>,
    /// Where things are saved. The page never names a folder to write to; it asks for
    /// one to be chosen here and is told the result.
    places: Mutex<Places>,
}

/// The page can name any path it likes, so only what this program made is shown.
#[derive(Default)]
struct Revealable {
    /// The last conversion's videos and their folder; replaced by the next conversion.
    result: HashSet<PathBuf>,
    /// Pictures saved from the viewer.
    pictures: HashSet<PathBuf>,
    /// Clips saved from the viewer.
    clips: HashSet<PathBuf>,
}

impl Revealable {
    fn allows(&self, path: &Path) -> bool {
        self.result.contains(path) || self.pictures.contains(path) || self.clips.contains(path)
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Start {
    inputs: Vec<String>,
    /// Developer aids for looking at states that otherwise need clicks or another system:
    /// MCAP2MP4_CONVERT=1 converts as soon as the recordings are read, MCAP2MP4_SHOW opens
    /// a sheet (options) or the viewer (view), MCAP2MP4_AT jumps the viewer that
    /// many seconds in, MCAP2MP4_DECODING tries a decoding choice without saving it,
    /// MCAP2MP4_SCHEME forces light or dark, MCAP2MP4_OS shows another system's look
    /// (macos, windows, linux). MCAP2MP4_OUT saves this session's videos, pictures and
    /// clips in that folder instead of beside the recordings, so a check leaves nothing
    /// among them; MCAP2MP4_SEND_LOGS does what the Send Logs menu item does.
    convert: bool,
    show: Option<String>,
    at: Option<f64>,
    decoding: Option<String>,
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
    /// `recording` (converted to a video) or `video` (an MP4 that is already one).
    kind: &'static str,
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
    /// Reading was stopped before it finished, so cameras and times may be missing.
    stopped: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ConvertRequest {
    inputs: Vec<String>,
    join: bool,
    split_gb: Option<f64>,
    start: Option<String>,
    end: Option<String>,
    /// Re-encode the video instead of copying it; absent means copy.
    smaller: Option<Smaller>,
}

/// The page's "Make videos smaller" choice of format, by name.
#[derive(Deserialize)]
struct Smaller {
    /// `h265` (the default when absent) or `h264`.
    codec: Option<String>,
}

/// Turns the page's names into encoder settings; a name this program does not know is an
/// error for the page to show, never a quiet fall back to copying.
fn reencode_for(smaller: Option<&Smaller>) -> Result<Option<Reencode>, String> {
    let Some(smaller) = smaller else {
        return Ok(None);
    };
    let codec = match smaller.codec.as_deref() {
        None | Some("h265") => Codec::H265,
        Some("h264") => Codec::H264,
        Some(other) => return Err(format!("unknown video format \"{other}\"")),
    };
    Ok(Some(reencode::same_quality(codec)))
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
        decoding: std::env::var("MCAP2MP4_DECODING").ok(),
        at: std::env::var("MCAP2MP4_AT")
            .ok()
            .and_then(|seconds| seconds.parse().ok()),
        scheme: std::env::var("MCAP2MP4_SCHEME").ok(),
        os: std::env::var("MCAP2MP4_OS").ok(),
    }
}

/// Times typed for the end of a range name a whole second; the engine keeps frames up to
/// and including the end, so the range runs to the last nanosecond of that second.
fn end_of_second(ns: u64) -> u64 {
    ns.saturating_add(999_999_999)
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
    let stopped = session.cancel.load(Ordering::Relaxed);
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
                kind: if camera.is_video {
                    "video"
                } else {
                    "recording"
                },
            }
        })
        .collect();
    let first = library.cameras.iter().map(|c| c.span().0).min();
    let last = library.cameras.iter().map(|c| c.span().1).max();
    let view = ScanView {
        recordings: library.recordings + library.videos,
        cameras,
        problems: library.problems.clone(),
        default_out_dir: {
            let mut places = session.places.lock().unwrap();
            places.opened(&inputs, first);
            text(&places.out_dir())
        },
        first: first.map(timeutil::display).unwrap_or_default(),
        last: last.map(timeutil::display).unwrap_or_default(),
        first_ms: first.unwrap_or(0) as f64 / 1e6,
        last_ms: last.unwrap_or(0) as f64 / 1e6,
        stopped,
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
        library
            .frame(camera, index)
            .map(std::borrow::Cow::into_owned)
    });
    Response::new(picture.unwrap_or_default())
}

/// Where each of a camera's frames sits, when it is shown, and which are keyframes: per
/// frame, two f64s of milliseconds since 1970 UTC (see `FrameRef::time` and `shown`) and a
/// byte of flags: 1 for a keyframe, 2 for a frame to skip right after a jump
/// (`FrameRef::leading`).
#[tauri::command]
fn camera_index(session: State<Session>, camera: usize) -> Response {
    let mut out = Vec::new();
    if let Some(library) = library(&session) {
        for frame in library.cameras.get(camera).map_or(&[][..], |c| &c.frames) {
            out.extend_from_slice(&(frame.time as f64 / 1e6).to_le_bytes());
            out.extend_from_slice(&(frame.shown as f64 / 1e6).to_le_bytes());
            out.push(u8::from(frame.keyframe) | (u8::from(frame.leading) << 1));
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
            out.extend_from_slice(&frame);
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
    let inputs = convert::without_videos(&paths(&request.inputs));
    let time = |text: &Option<String>| -> Result<Option<u64>, String> {
        match text.as_deref().map(str::trim) {
            None | Some("") => Ok(None),
            Some(text) => timeutil::parse(text)
                .map(Some)
                .map_err(|e| format!("{e:#}")),
        }
    };
    let (start, end) = (time(&request.start)?, time(&request.end)?);
    if let (Some(start), Some(end)) = (start, end) {
        if end <= start {
            return Err("the end time must be after the start time".into());
        }
    }
    let reencode = reencode_for(request.smaller.as_ref())?;
    let options = Options {
        out_dir: session.places.lock().unwrap().out_dir(),
        join: request.join,
        start,
        end: end.map(end_of_second),
        // The MP4's own index adds a little on top of the video, so aim lower.
        split_bytes: request
            .split_gb
            .filter(|gb| *gb > 0.0)
            .map(|gb| (gb * 1e9 * 0.98) as u64),
        reencode,
    };
    session.cancel.store(false, Ordering::Relaxed);
    session.revealable.lock().unwrap().result.clear();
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
            let (videos, problems) = videos_and_problems(summary.rows, &options.out_dir);
            {
                let mut revealable = session.revealable.lock().unwrap();
                revealable.result = videos.iter().map(|v| PathBuf::from(&v.path)).collect();
                revealable.result.insert(options.out_dir.clone());
            }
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

/// Splits a conversion's rows into the videos written and what went wrong, as the page
/// shows them.
fn videos_and_problems(rows: Vec<convert::Row>, out_dir: &Path) -> (Vec<VideoView>, Vec<String>) {
    let (written, failed): (Vec<_>, Vec<_>) =
        rows.into_iter().partition(|row| !row.file_name.is_empty());
    let videos = written
        .into_iter()
        .map(|row| {
            let path = out_dir.join(&row.file_name);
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
    (videos, problems)
}

/// Saves the parts marked in the viewer (milliseconds since 1970 UTC, start and end) as
/// videos in a `clips` folder inside the videos' folder: one per camera and part, or with
/// `join` one per camera holding all its parts. Each plays from the moment its part starts.
/// `smaller` re-encodes them as Convert would.
#[tauri::command(async)]
fn save_clips(
    session: State<Session>,
    ranges: Vec<[f64; 2]>,
    join: bool,
    smaller: Option<Smaller>,
) -> Result<JobResult, String> {
    let ranges = ranges
        .iter()
        .map(|&[start_ms, end_ms]| {
            if start_ms >= 0.0 && end_ms > start_ms {
                Ok(((start_ms * 1e6) as u64, end_of_millisecond(end_ms)))
            } else {
                Err("a clip must end after it starts".to_string())
            }
        })
        .collect::<Result<Vec<_>, _>>()?;
    let reencode = reencode_for(smaller.as_ref())?;
    let (inputs, out_dir) = {
        let places = session.places.lock().unwrap();
        // Videos that are open are already videos; clips are cut from the recordings.
        (
            convert::without_videos(places.inputs()),
            places.out_dir().join("clips"),
        )
    };
    session.cancel.store(false, Ordering::Relaxed);
    let summary = clips::save(
        &inputs,
        &ranges,
        &out_dir,
        reencode,
        join,
        &mut |_| {},
        &session.cancel,
    )
    .map_err(|e| format!("{e:#}"))?;
    let (videos, problems) = videos_and_problems(summary.rows, &out_dir);
    session
        .revealable
        .lock()
        .unwrap()
        .clips
        .extend(videos.iter().map(|v| PathBuf::from(&v.path)));
    Ok(JobResult {
        cancelled: false,
        out_dir: text(&out_dir),
        videos,
        problems,
    })
}

/// The last nanosecond of the millisecond `ms` falls in, so a part's last frame is kept.
fn end_of_millisecond(ms: f64) -> u64 {
    ((ms.floor() + 1.0) * 1e6) as u64 - 1
}

/// Saves a picture taken in the viewer. The body is the PNG; the headers say which camera
/// it shows and the moment (milliseconds since 1970 UTC). It goes in a `pictures` folder
/// inside the videos' folder. Returns the file's path.
#[tauri::command]
fn save_picture(
    session: State<Session>,
    request: tauri::ipc::Request<'_>,
) -> Result<String, String> {
    let tauri::ipc::InvokeBody::Raw(png) = request.body() else {
        return Err("the picture did not arrive".into());
    };
    let header = |name: &str| {
        request
            .headers()
            .get(name)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
    };
    let camera: usize = header("camera")
        .parse()
        .map_err(|_| "which camera?".to_string())?;
    let millis: u64 = header("time")
        .parse()
        .map_err(|_| "which moment?".to_string())?;
    let label = library(&session)
        .and_then(|library| library.cameras.get(camera).map(|c| c.label.clone()))
        .ok_or("that camera is no longer open")?;
    let folder = session.places.lock().unwrap().out_dir().join("pictures");
    std::fs::create_dir_all(&folder)
        .map_err(|e| format!("cannot create {}: {e}", folder.display()))?;
    // The time is in the name to the millisecond, so pictures of different moments never
    // overwrite each other.
    let name = format!(
        "{}_{}.{:03}Z.png",
        crate::naming::sanitize(&label),
        timeutil::for_file_name(millis * 1_000_000).trim_end_matches('Z'),
        millis % 1000
    );
    let path = folder.join(name);
    std::fs::write(&path, png).map_err(|e| format!("cannot write {}: {e}", path.display()))?;
    session
        .revealable
        .lock()
        .unwrap()
        .pictures
        .insert(path.clone());
    Ok(text(&path))
}

/// Where the open recordings' videos will be saved, and whether that folder was picked
/// for this set alone.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct OutDirView {
    path: String,
    chosen: bool,
}

fn out_dir_view(places: &Places) -> OutDirView {
    OutDirView {
        path: text(&places.out_dir()),
        chosen: places.chosen(),
    }
}

#[tauri::command]
fn out_dir(session: State<Session>) -> OutDirView {
    out_dir_view(&session.places.lock().unwrap())
}

/// Lets the person pick a folder for this set of recordings. None if they cancel.
#[tauri::command(async)]
fn choose_out_dir(app: tauri::AppHandle, session: State<Session>) -> Option<OutDirView> {
    let folder = pick_folder(&app, "Save videos to")?;
    let mut places = session.places.lock().unwrap();
    places.choose(folder);
    Some(out_dir_view(&places))
}

#[tauri::command]
fn use_default_out_dir(session: State<Session>) -> OutDirView {
    let mut places = session.places.lock().unwrap();
    places.use_default();
    out_dir_view(&places)
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SettingsView {
    /// The one place everything is saved under; none means beside the recordings.
    save_location: Option<String>,
    decoding: Decoding,
}

fn settings_view(settings: &Settings) -> SettingsView {
    SettingsView {
        save_location: settings.save_location.as_deref().map(text),
        decoding: settings.decoding,
    }
}

#[tauri::command]
fn settings(session: State<Session>) -> SettingsView {
    settings_view(&session.places.lock().unwrap().settings)
}

/// Lets the person pick the one place everything is saved under, and remembers it. None
/// if they cancel.
#[tauri::command(async)]
fn choose_save_location(
    app: tauri::AppHandle,
    session: State<Session>,
) -> Result<Option<SettingsView>, String> {
    let Some(folder) = pick_folder(&app, "Save everything in") else {
        return Ok(None);
    };
    change_settings(&app, &session, |settings| {
        settings.save_location = Some(folder)
    })
    .map(Some)
}

/// Sets how the viewer decodes video, and remembers it.
#[tauri::command]
fn set_decoding(
    app: tauri::AppHandle,
    session: State<Session>,
    decoding: Decoding,
) -> Result<SettingsView, String> {
    change_settings(&app, &session, |settings| settings.decoding = decoding)
}

/// Goes back to saving beside the recordings.
#[tauri::command]
fn clear_save_location(
    app: tauri::AppHandle,
    session: State<Session>,
) -> Result<SettingsView, String> {
    change_settings(&app, &session, |settings| settings.save_location = None)
}

fn change_settings(
    app: &tauri::AppHandle,
    session: &Session,
    change: impl FnOnce(&mut Settings),
) -> Result<SettingsView, String> {
    let mut places = session.places.lock().unwrap();
    change(&mut places.settings);
    let file = settings_file(app).ok_or("this system has no place to keep settings")?;
    places.settings.store(&file).map_err(|e| format!("{e:#}"))?;
    Ok(settings_view(&places.settings))
}

fn settings_file(app: &tauri::AppHandle) -> Option<PathBuf> {
    Some(app.path().app_config_dir().ok()?.join("settings.json"))
}

fn pick_folder(app: &tauri::AppHandle, title: &str) -> Option<PathBuf> {
    app.dialog()
        .file()
        .set_title(title)
        .blocking_pick_folder()?
        .into_path()
        .ok()
}

/// Stops the scan or conversion under way.
#[tauri::command]
fn cancel(session: State<Session>) {
    session.cancel.store(true, Ordering::Relaxed);
}

/// Shows a file or folder in the system's file browser. Only paths this program produced
/// are accepted.
#[tauri::command]
fn reveal(session: State<Session>, path: String) -> Result<(), String> {
    let path = PathBuf::from(path);
    if !session.revealable.lock().unwrap().allows(&path) {
        return Err("that is not a file this program made".into());
    }
    // Nothing useful can be done if the file browser will not start.
    if let Ok(mut child) = file_browser(&path).spawn() {
        // Waiting in the background keeps the finished process from lingering on Unix.
        std::thread::spawn(move || {
            let _ = child.wait();
        });
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn file_browser(path: &Path) -> Command {
    let mut command = Command::new("open");
    if path.is_file() {
        command.arg("-R");
    }
    command.arg(path);
    command
}

#[cfg(windows)]
fn file_browser(path: &Path) -> Command {
    use std::os::windows::process::CommandExt;
    let mut command = Command::new("explorer");
    if path.is_file() {
        // Explorer wants "/select," and the quoted path as one argument; the usual
        // quoting would put the quotes around both.
        command.raw_arg(format!("/select,\"{}\"", path.display()));
    } else {
        command.arg(path);
    }
    command
}

#[cfg(not(any(target_os = "macos", windows)))]
fn file_browser(path: &Path) -> Command {
    // Linux has no common way to select a file, so its folder is opened instead.
    let target = if path.is_file() {
        path.parent().unwrap_or(path)
    } else {
        path
    };
    let mut command = Command::new("xdg-open");
    command.arg(target);
    command
}

/// Problems in the page's own code, and its playback checks: printed where the program was
/// started, and kept in the program log (a Windows window program has nowhere to print).
#[tauri::command]
fn page_error(message: String) {
    eprintln!("mcap2mp4 page: {message}");
    applog::line(&format!("page: {message}"));
}

const SETTINGS_MENU_ID: &str = "settings";
const SEND_LOGS_MENU_ID: &str = "send-logs";

/// Zips the program log, the settings and a few facts about this computer into the
/// documents folder's `mcap2mp4` folder, for the person to email. Recordings and videos
/// are never included.
fn save_logs_for_sending(app: &tauri::AppHandle) -> anyhow::Result<PathBuf> {
    let mut entries = Vec::new();
    if let Ok(folder) = app.path().app_log_dir() {
        for name in [applog::OLD_NAME, applog::LOG_NAME] {
            if let Ok(bytes) = std::fs::read(folder.join(name)) {
                entries.push((name.to_string(), bytes));
            }
        }
    }
    if let Some(bytes) = settings_file(app).and_then(|file| std::fs::read(file).ok()) {
        entries.push(("settings.json".to_string(), bytes));
    }
    let cores = std::thread::available_parallelism().map_or(0, |n| n.get());
    let memory = crate::machine::memory().map_or("unknown".to_string(), |b| {
        format!("{:.1} GB", b as f64 / 1e9)
    });
    entries.push((
        "computer.txt".to_string(),
        format!("{}\n{cores} cores\n{memory} of memory\n", applog::about()).into_bytes(),
    ));
    let folder = app.path().document_dir()?.join("mcap2mp4");
    std::fs::create_dir_all(&folder)?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as u64);
    let out = folder.join(format!(
        "mcap2mp4-logs-{}.zip",
        timeutil::for_file_name(now)
    ));
    applog::line(&format!("logs saved for sending: {}", out.display()));
    applog::write_zip(&out, &entries)?;
    Ok(out)
}

/// Saves the logs (see [`save_logs_for_sending`]), shows the file, and says to email it.
fn send_logs(app: &tauri::AppHandle) {
    let (text, kind) = match save_logs_for_sending(app) {
        Ok(out) => {
            if let Ok(mut child) = file_browser(&out).spawn() {
                std::thread::spawn(move || {
                    let _ = child.wait();
                });
            }
            let name = out
                .file_name()
                .map_or(String::new(), |n| n.to_string_lossy().into_owned());
            let folder = out.parent().map_or(String::new(), text);
            (
                format!(
                    "The logs are saved as {name} in {folder}.\n\nPlease email this file to \
                     the person who supports mcap2mp4 for you, with a few words on what you \
                     were doing when the problem happened.\n\nIt holds the program's log \
                     (what was converted and saved, and any errors), its settings and a \
                     summary of this computer. It does not hold your recordings or videos, \
                     but it does name their files and folders."
                ),
                MessageDialogKind::Info,
            )
        }
        Err(e) => (
            format!("The logs could not be saved: {e:#}"),
            MessageDialogKind::Error,
        ),
    };
    app.dialog()
        .message(text)
        .title("Send Logs")
        .kind(kind)
        .show(|_| {});
}

/// Puts "Settings…" in the menu bar where each system keeps it: in the program's own menu
/// on macOS, and in the first menu elsewhere.
fn add_settings_to_menu(app: &tauri::AppHandle) -> tauri::Result<()> {
    let menu = Menu::default(app)?;
    let settings = MenuItemBuilder::with_id(SETTINGS_MENU_ID, "Settings…")
        .accelerator("CmdOrCtrl+,")
        .build(app)?;
    let send_logs = MenuItemBuilder::with_id(SEND_LOGS_MENU_ID, "Send Logs…").build(app)?;
    if let Some(MenuItemKind::Submenu(first)) = menu.items()?.first() {
        let separator = PredefinedMenuItem::separator(app)?;
        if cfg!(target_os = "macos") {
            // The program's menu opens with "About"; Settings goes right under it.
            first.insert_items(&[&separator, &settings, &send_logs], 1)?;
        } else {
            first.insert_items(&[&settings, &send_logs, &separator], 0)?;
        }
    }
    app.set_menu(menu)?;
    Ok(())
}

/// Opens the window with `inputs` already listed and returns when it is closed.
pub fn run(inputs: Vec<PathBuf>) -> anyhow::Result<()> {
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .manage(Session {
            initial: inputs,
            ..Session::default()
        })
        .setup(|app| {
            let handle = app.handle();
            if let Ok(folder) = handle.path().app_log_dir() {
                applog::start(&folder);
            }
            if let Some(file) = settings_file(handle) {
                app.state::<Session>().places.lock().unwrap().settings = Settings::load(&file);
            }
            add_settings_to_menu(handle)?;
            if let Some(folder) = std::env::var_os("MCAP2MP4_OUT") {
                let session = app.state::<Session>();
                session.places.lock().unwrap().choose(PathBuf::from(folder));
            }
            // Developer aid: what the Send Logs menu item does, without the click.
            if std::env::var_os("MCAP2MP4_SEND_LOGS").is_some() {
                let app = handle.clone();
                std::thread::spawn(move || send_logs(&app));
            }
            Ok(())
        })
        .on_menu_event(|app, event| {
            if event.id() == SETTINGS_MENU_ID {
                // The page shows the sheet; it may be closing, then there is nobody to tell.
                let _ = app.emit("open-settings", ());
            } else if event.id() == SEND_LOGS_MENU_ID {
                let app = app.clone();
                std::thread::spawn(move || send_logs(&app));
            }
        })
        .invoke_handler(tauri::generate_handler![
            start,
            scan_recordings,
            keyframe,
            camera_index,
            camera_frames,
            convert_recordings,
            save_picture,
            save_clips,
            out_dir,
            choose_out_dir,
            use_default_out_dir,
            settings,
            choose_save_location,
            clear_save_location,
            set_decoding,
            cancel,
            reveal,
            page_error
        ])
        .run(tauri::generate_context!())
        .map_err(|e| anyhow!("cannot open the window: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_what_the_program_made_can_be_shown() {
        let mut revealable = Revealable::default();
        revealable.result.insert(PathBuf::from("/out/a.mp4"));
        revealable
            .pictures
            .insert(PathBuf::from("/out/pictures/a.png"));
        assert!(revealable.allows(Path::new("/out/a.mp4")));
        assert!(revealable.allows(Path::new("/out/pictures/a.png")));
        assert!(!revealable.allows(Path::new("/out/b.mp4")));
        assert!(!revealable.allows(Path::new("/etc/passwd")));
    }

    #[test]
    fn smaller_names_become_settings_and_unknown_ones_are_errors() {
        let smaller = |codec: Option<&str>| Smaller {
            codec: codec.map(String::from),
        };
        assert_eq!(reencode_for(None), Ok(None));
        let default = reencode_for(Some(&smaller(None))).unwrap().unwrap();
        assert_eq!(default, reencode::same_quality(Codec::H265));
        let h264 = reencode_for(Some(&smaller(Some("h264")))).unwrap();
        assert_eq!(h264, Some(reencode::same_quality(Codec::H264)));
        assert!(reencode_for(Some(&smaller(Some("vp9")))).is_err());
    }

    #[test]
    fn an_end_time_includes_all_of_its_second() {
        let end = end_of_second(timeutil::parse("2026-01-02 03:04:05").unwrap());
        // A frame half a second into 03:04:05 is kept; the next second's first is not.
        assert!(1_767_323_045_500_000_000 <= end);
        assert!(end < 1_767_323_046_000_000_000);
        assert_eq!(end_of_second(u64::MAX), u64::MAX);
    }
}
