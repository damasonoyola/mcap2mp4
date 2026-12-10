//! Reads the camera video out of an MCAP recording.
//!
//! Recordings are often cut off mid-write (the recorder lost power, the copy was interrupted).
//! Reading goes front to back and keeps every complete frame before the cut.

use anyhow::{bail, Context, Result};
use enumset::enum_set;
use foxglove_protos::foxglove::CompressedVideo::CompressedVideo;
use mcap::read::{MessageStream, Options};
use protobuf::Message as _;
use std::fs::File;
use std::path::Path;

/// The message type that carries compressed camera video. Cameras are found by this type,
/// never by name.
const VIDEO_SCHEMA: &str = "foxglove.CompressedVideo";

/// Every MCAP file starts with these eight bytes.
const MCAP_MAGIC: &[u8] = b"\x89MCAP0\r\n";

pub struct Frame<'a> {
    /// Topic the frame was recorded on; one topic is one camera.
    pub topic: &'a str,
    /// When the frame was recorded, nanoseconds since 1970 UTC.
    pub log_time: u64,
    /// Video format as written by the recorder, lower case (`h264`).
    pub format: &'a str,
    pub data: &'a [u8],
}

#[derive(Debug, Default)]
pub struct ReadResult {
    pub frames: u64,
    /// Set when reading stopped before the end of the file, with the reason.
    pub cut_off: Option<String>,
}

/// Calls `on_frame` for every video frame in file order. An error from `on_frame` stops
/// the read and is returned.
pub fn read_video(
    path: &Path,
    mut on_frame: impl FnMut(Frame) -> Result<()>,
) -> Result<ReadResult> {
    let file = File::open(path).with_context(|| format!("cannot open {}", path.display()))?;
    // SAFETY: the map is read only; if another program truncates the file while we read,
    // the worst case is a crash, the same as reading any file that vanishes.
    let map = unsafe { memmap2::Mmap::map(&file) }
        .with_context(|| format!("cannot read {}", path.display()))?;
    // Checked here because the MCAP library only reports a wrong start as a read error
    // part-way in, which would look like a cut-off recording.
    if !map.starts_with(MCAP_MAGIC) {
        bail!("this is not an MCAP recording");
    }
    let stream = MessageStream::new_with_options(&map, enum_set!(Options::IgnoreEndMagic))
        .context("this is not an MCAP recording")?;

    let mut result = ReadResult::default();
    for message in stream {
        let message = match message {
            Ok(message) => message,
            Err(e) => {
                result.cut_off = Some(e.to_string());
                break;
            }
        };
        let is_video = message
            .channel
            .schema
            .as_ref()
            .is_some_and(|s| s.name == VIDEO_SCHEMA);
        if !is_video {
            continue;
        }
        let video = match CompressedVideo::parse_from_bytes(&message.data) {
            Ok(video) => video,
            Err(e) => {
                result.cut_off = Some(format!("unreadable video message: {e}"));
                break;
            }
        };
        if video.data.is_empty() {
            continue;
        }
        result.frames += 1;
        on_frame(Frame {
            topic: &message.channel.topic,
            log_time: message.log_time,
            format: &video.format.to_ascii_lowercase(),
            data: &video.data,
        })?;
    }
    Ok(result)
}
