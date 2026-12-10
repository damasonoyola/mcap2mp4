//! Reads the camera video out of an MCAP recording.
//!
//! Recordings are often cut off mid-write (the recorder lost power, the copy was interrupted).
//! Reading goes front to back and keeps every complete frame before the cut.

use anyhow::{bail, Context, Result};
use enumset::enum_set;
use mcap::read::{MessageStream, Options};
use std::borrow::Cow;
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
    /// Where `data` starts in the recording, when its bytes lie in the file as they are.
    /// None when the recorder compressed that part of the file.
    pub position: Option<u64>,
}

#[derive(Debug, Default)]
pub struct ReadResult {
    pub frames: u64,
    /// Set when reading stopped before the end of the file, with the reason.
    pub cut_off: Option<String>,
}

/// The two fields of a `foxglove.CompressedVideo` message the program uses.
struct VideoMessage<'a> {
    data: &'a [u8],
    format: &'a str,
}

/// Picks the video bytes and format out of a `foxglove.CompressedVideo` message without
/// copying them. The message is in protobuf's wire format: a run of fields, each a number
/// and type followed by its value. None if the bytes are not such a message.
fn parse_video(mut message: &[u8]) -> Option<VideoMessage<'_>> {
    const DATA: u64 = 3;
    const FORMAT: u64 = 4;

    fn varint(bytes: &mut &[u8]) -> Option<u64> {
        let mut value = 0u64;
        for shift in (0..64).step_by(7) {
            let (&byte, rest) = bytes.split_first()?;
            *bytes = rest;
            value |= u64::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                return Some(value);
            }
        }
        None
    }
    fn take<'a>(bytes: &mut &'a [u8], count: usize) -> Option<&'a [u8]> {
        if bytes.len() < count {
            return None;
        }
        let (head, rest) = bytes.split_at(count);
        *bytes = rest;
        Some(head)
    }

    let mut video = VideoMessage {
        data: &[],
        format: "",
    };
    while !message.is_empty() {
        let tag = varint(&mut message)?;
        match tag & 7 {
            0 => {
                varint(&mut message)?;
            }
            1 => {
                take(&mut message, 8)?;
            }
            2 => {
                let length = usize::try_from(varint(&mut message)?).ok()?;
                let value = take(&mut message, length)?;
                match tag >> 3 {
                    DATA => video.data = value,
                    FORMAT => video.format = std::str::from_utf8(value).ok()?,
                    _ => {}
                }
            }
            5 => {
                take(&mut message, 4)?;
            }
            _ => return None,
        }
    }
    Some(video)
}

/// Calls `on_frame` for every video frame in file order. An error from `on_frame` stops
/// the read and is returned.
pub fn read_video(path: &Path, on_frame: impl FnMut(Frame) -> Result<()>) -> Result<ReadResult> {
    let file = File::open(path).with_context(|| format!("cannot open {}", path.display()))?;
    // SAFETY: the map is read only; if another program truncates the file while we read,
    // the worst case is a crash, the same as reading any file that vanishes.
    let map = unsafe { memmap2::Mmap::map(&file) }
        .with_context(|| format!("cannot read {}", path.display()))?;
    read_video_in(&map, on_frame)
}

/// As [`read_video`], for a recording already in memory. Frame positions count from the
/// start of `recording`.
pub fn read_video_in(
    recording: &[u8],
    mut on_frame: impl FnMut(Frame) -> Result<()>,
) -> Result<ReadResult> {
    // Checked here because the MCAP library only reports a wrong start as a read error
    // part-way in, which would look like a cut-off recording.
    if !recording.starts_with(MCAP_MAGIC) {
        bail!("this is not an MCAP recording");
    }
    let stream = MessageStream::new_with_options(recording, enum_set!(Options::IgnoreEndMagic))
        .context("this is not an MCAP recording")?;
    let whole = recording.as_ptr_range();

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
        let Some(video) = parse_video(&message.data) else {
            result.cut_off = Some("unreadable video message".to_string());
            break;
        };
        if video.data.is_empty() {
            continue;
        }
        // A message borrowed from the recording points into it; one from a compressed
        // part of the file is a separate copy and has no position.
        let position = match &message.data {
            Cow::Borrowed(_) if whole.contains(&video.data.as_ptr()) => {
                Some(video.data.as_ptr() as u64 - whole.start as u64)
            }
            _ => None,
        };
        result.frames += 1;
        on_frame(Frame {
            topic: &message.channel.topic,
            log_time: message.log_time,
            format: &video.format.to_ascii_lowercase(),
            data: video.data,
            position,
        })?;
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use foxglove_protos::foxglove::CompressedVideo::CompressedVideo;
    use protobuf::Message as _;

    #[test]
    fn video_message_is_read_as_a_protobuf_library_writes_it() {
        let mut written = CompressedVideo::new();
        written.timestamp =
            protobuf::MessageField::some(protobuf::well_known_types::timestamp::Timestamp {
                seconds: 1_700_000_000,
                nanos: 5,
                ..Default::default()
            });
        written.frame_id = "front".into();
        written.data = vec![0, 0, 1, 0x65, 7, 8, 9];
        written.format = "h264".into();
        let bytes = written.write_to_bytes().unwrap();
        let read = parse_video(&bytes).unwrap();
        assert_eq!((read.data, read.format), (&written.data[..], "h264"));
    }

    #[test]
    fn empty_and_damaged_messages() {
        let empty = parse_video(&[]).unwrap();
        assert!(empty.data.is_empty() && empty.format.is_empty());
        // Field 3 says ten bytes follow, but only two do.
        assert!(parse_video(&[0x1a, 10, 1, 2]).is_none());
        // Wire type 7 does not exist.
        assert!(parse_video(&[0x1f]).is_none());
    }

    #[test]
    fn not_a_recording() {
        assert!(read_video_in(b"hello", |_| Ok(())).is_err());
    }
}
