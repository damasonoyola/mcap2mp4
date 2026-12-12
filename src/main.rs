// A Windows program is either a console program, which opens a console window when
// double-clicked, or a window program, which prints nothing to a terminal. This one is
// used through its window, so release builds are window programs. Command-line output
// still reaches a file or pipe (`mcap2mp4 info ... > out.txt`), just not the terminal.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

use anyhow::{bail, Result};
use clap::{CommandFactory, Parser, Subcommand};
use mcap2mp4::convert::{self, Event, Options};
use mcap2mp4::reencode::{self, Codec};
use mcap2mp4::{naming, reader, timeutil};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::AtomicBool;

#[derive(Parser)]
#[command(
    name = "mcap2mp4",
    version,
    about = "Turns camera recordings (.mcap) into .mp4 videos"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Convert recordings to MP4, one video per camera
    Convert {
        /// Recordings, or folders that contain them
        #[arg(required = true)]
        inputs: Vec<PathBuf>,
        /// Folder for the videos [default: an "mp4" folder next to the first input]
        #[arg(short, long)]
        out: Option<PathBuf>,
        /// Write one video per recording file instead of joining each camera's files
        #[arg(long)]
        separate: bool,
        /// Keep only video from this time on (UTC), e.g. "2026-01-02 03:04:05"
        #[arg(long)]
        start: Option<String>,
        /// Keep only video up to this time (UTC)
        #[arg(long)]
        end: Option<String>,
        /// Start a new file before a video passes this size, e.g. 1 for chat uploads
        #[arg(long, value_name = "GB")]
        split_gb: Option<f64>,
        /// Re-encode to make videos smaller at the same quality (slow). A video that would
        /// not come out smaller is copied as recorded instead
        #[arg(long)]
        smaller: bool,
        /// Video format when re-encoding
        #[arg(long, value_enum, default_value_t = CodecArg::H265, requires = "smaller")]
        codec: CodecArg,
        /// Re-encoding quality number to use instead of searching for the same-quality one:
        /// lower is better and larger
        #[arg(long, requires = "smaller", value_parser = clap::value_parser!(u8).range(0..=51))]
        crf: Option<u8>,
        /// Re-encoding speed instead of medium: slower gives smaller files
        #[arg(long, value_name = "NAME", requires = "smaller", value_parser = reencode::EFFORTS)]
        effort: Option<String>,
        /// Shrink the picture to at most this many lines high when re-encoding (with --crf:
        /// a shrunk picture cannot be measured against the recording)
        #[arg(long, value_name = "N", requires_all = ["smaller", "crf"], value_parser = clap::value_parser!(u32).range(2..))]
        max_height: Option<u32>,
        /// Keep the re-encode even when it is larger, for comparing the two (with --crf)
        #[arg(long, requires_all = ["smaller", "crf"], hide = true)]
        always_reencode: bool,
    },
    /// List the cameras in recordings
    Info {
        #[arg(required = true)]
        inputs: Vec<PathBuf>,
    },
    /// Open the window with these recordings or folders already listed
    Window { inputs: Vec<PathBuf> },
    /// Print every video frame's time and SHA-256, for checking against another reader
    #[command(hide = true)]
    Frames { input: PathBuf },
    /// Print the mean SSIM of a video against a reference, for checking the measure
    #[command(hide = true)]
    Ssim { reference: PathBuf, video: PathBuf },
}

#[derive(Clone, Copy, clap::ValueEnum)]
enum CodecArg {
    H264,
    H265,
}

fn main() -> ExitCode {
    // Started with nothing after the program name (a double-click), or with files or
    // folders dropped on its icon, which arrive as bare paths: open the window.
    let args: Vec<PathBuf> = std::env::args_os().skip(1).map(PathBuf::from).collect();
    if args.is_empty() || starts_with_paths(&args) {
        return open_window(args);
    }
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(e) if e.use_stderr() => {
            tell(&format!("{e}"));
            return ExitCode::FAILURE;
        }
        // --help and --version are not failures.
        Err(e) => e.exit(),
    };
    if let Command::Window { inputs } = &cli.command {
        return open_window(inputs.clone());
    }
    match run(cli) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("mcap2mp4: {e:#}");
            ExitCode::FAILURE
        }
    }
}

/// True when the first argument is an existing file or folder rather than a subcommand.
fn starts_with_paths(args: &[PathBuf]) -> bool {
    let first = args[0].to_string_lossy();
    !first.starts_with('-') && Cli::command().find_subcommand(&*first).is_none() && args[0].exists()
}

fn open_window(inputs: Vec<PathBuf>) -> ExitCode {
    match mcap2mp4::init().and_then(|()| mcap2mp4::gui::run(inputs)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            tell(&format!("mcap2mp4: {e:#}"));
            ExitCode::FAILURE
        }
    }
}

/// Says why the program cannot go on. A Windows release build has no terminal, so a
/// double-click would otherwise do nothing at all: there the message is shown in a box.
/// Not when the error output goes somewhere (a file, a pipe, a script's terminal): a box
/// waits for a click, and a program started by a script or over a remote login would then
/// hang where nobody sees it.
fn tell(message: &str) {
    eprintln!("{message}");
    #[cfg(windows)]
    if !error_output_goes_somewhere() {
        message_box(message);
    }
}

/// Whether what is printed as an error reaches a file, a pipe or a terminal. A window
/// program started by a double-click has no error output at all.
#[cfg(windows)]
fn error_output_goes_somewhere() -> bool {
    use std::ffi::c_void;
    #[link(name = "kernel32")]
    extern "system" {
        fn GetStdHandle(which: u32) -> *mut c_void;
        fn GetFileType(handle: *mut c_void) -> u32;
    }
    const STD_ERROR_HANDLE: u32 = -12i32 as u32;
    const FILE_TYPE_UNKNOWN: u32 = 0;
    // SAFETY: both calls only look at the process's own error handle; a null or invalid
    // handle is answered with FILE_TYPE_UNKNOWN.
    unsafe {
        let handle = GetStdHandle(STD_ERROR_HANDLE);
        !handle.is_null() && handle as isize != -1 && GetFileType(handle) != FILE_TYPE_UNKNOWN
    }
}

#[cfg(windows)]
fn message_box(message: &str) {
    use std::ffi::c_void;
    #[link(name = "user32")]
    extern "system" {
        fn MessageBoxW(
            window: *mut c_void,
            text: *const u16,
            caption: *const u16,
            kind: u32,
        ) -> i32;
    }
    const MB_OK_AND_ERROR_ICON: u32 = 0x10;
    let wide = |text: &str| -> Vec<u16> { text.encode_utf16().chain(Some(0)).collect() };
    // SAFETY: both strings are NUL-terminated and outlive the call; a null window means
    // the box has no owner.
    unsafe {
        MessageBoxW(
            std::ptr::null_mut(),
            wide(message).as_ptr(),
            wide("mcap2mp4").as_ptr(),
            MB_OK_AND_ERROR_ICON,
        );
    }
}

fn run(cli: Cli) -> Result<ExitCode> {
    mcap2mp4::init()?;
    match cli.command {
        Command::Convert {
            inputs,
            out,
            separate,
            start,
            end,
            split_gb,
            smaller,
            codec,
            crf,
            effort,
            max_height,
            always_reencode,
        } => {
            let out_dir = out.unwrap_or_else(|| convert::default_out_dir(&inputs));
            let split_bytes = match split_gb {
                Some(gb) if gb > 0.0 => {
                    // The MP4's own index adds a little on top of the video, so aim lower.
                    Some((gb * 1e9 * 0.98) as u64)
                }
                Some(_) => bail!("--split-gb must be more than 0"),
                None => None,
            };
            let options = Options {
                out_dir,
                join: !separate,
                start: start.as_deref().map(timeutil::parse).transpose()?,
                end: end.as_deref().map(timeutil::parse).transpose()?,
                split_bytes,
                reencode: smaller.then(|| {
                    let codec = match codec {
                        CodecArg::H264 => Codec::H264,
                        CodecArg::H265 => Codec::H265,
                    };
                    let mut settings = reencode::same_quality(codec);
                    if let Some(crf) = crf {
                        // A quality number given by hand is used as it is, not searched for.
                        settings.crf = crf;
                        settings.target = None;
                    }
                    if let Some(effort) = effort {
                        settings.effort = reencode::EFFORTS
                            .into_iter()
                            .find(|name| *name == effort)
                            .expect("clap checked the name");
                    }
                    settings.max_height = max_height.or(settings.max_height);
                    settings.keep_if_smaller = !always_reencode;
                    settings
                }),
            };
            let summary = convert::convert(
                &inputs,
                &options,
                &mut |event| {
                    if let Event::Log(line) = event {
                        println!("{line}");
                    }
                },
                &AtomicBool::new(false),
            )?;
            Ok(if summary.failed == 0 {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            })
        }
        // `main` opens the window before the engine is set up here.
        Command::Window { .. } => unreachable!("main opens the window"),
        Command::Info { inputs } => {
            for path in convert::find_recordings(&inputs)? {
                info(&path);
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Frames { input } => {
            let mut out = std::io::stdout().lock();
            reader::read_video(&input, |frame| {
                let hash: String = Sha256::digest(frame.data)
                    .iter()
                    .map(|b| format!("{b:02x}"))
                    .collect();
                writeln!(out, "{} {hash}", frame.log_time)?;
                Ok(())
            })?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Ssim { reference, video } => {
            let (ssim, pictures) = mcap2mp4::quality::compare_videos(&reference, &video, None)?;
            println!("{ssim:.6} over {pictures} pictures");
            Ok(ExitCode::SUCCESS)
        }
    }
}

struct CameraInfo {
    format: String,
    frames: u64,
    /// Earliest and latest recorded times; a camera's clock can step backwards.
    first: u64,
    last: u64,
}

fn info(path: &std::path::Path) {
    let mut cameras: BTreeMap<String, CameraInfo> = BTreeMap::new();
    let read = reader::read_video(path, |frame| {
        let camera = cameras
            .entry(naming::camera_label(frame.topic).to_string())
            .or_insert_with(|| CameraInfo {
                format: frame.format.to_string(),
                frames: 0,
                first: frame.log_time,
                last: frame.log_time,
            });
        camera.frames += 1;
        camera.first = camera.first.min(frame.log_time);
        camera.last = camera.last.max(frame.log_time);
        Ok(())
    });
    println!("{}", path.display());
    match read {
        Err(e) => println!("  cannot be read: {e:#}"),
        Ok(read) => {
            if cameras.is_empty() {
                println!("  no camera video in this file");
            }
            for (label, c) in &cameras {
                println!(
                    "  {label}: {} frames, {}, {} to {} UTC ({:.1}s)",
                    c.frames,
                    c.format,
                    timeutil::display(c.first),
                    timeutil::display(c.last),
                    (c.last - c.first) as f64 / 1e9
                );
            }
            if let Some(reason) = read.cut_off {
                println!(
                    "  the file is cut off ({reason}); all complete frames before the cut are kept"
                );
            }
        }
    }
}
