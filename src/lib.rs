//! Engine behind mcap2mp4: reads camera recordings (MCAP) and writes MP4 files.

pub mod applog;
pub mod clips;
pub mod convert;
pub mod encode;
pub mod gui;
pub mod h264;
pub mod h265;
pub mod library;
pub mod machine;
pub mod mp4in;
pub mod mp4out;
pub mod naming;
pub mod places;
pub mod quality;
pub mod reader;
pub mod reencode;
pub mod timeutil;
pub mod video;

/// Call once before using the engine.
pub fn init() -> anyhow::Result<()> {
    ffmpeg_next::init()?;
    // FFmpeg prints its own warnings to the terminal; ours are reported through the log.
    unsafe { ffmpeg_next::ffi::av_log_set_level(ffmpeg_next::ffi::AV_LOG_ERROR) };
    Ok(())
}
