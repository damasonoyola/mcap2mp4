//! Reads the camera video out of an MCAP recording.
//!
//! Recordings are often cut off mid-write (the recorder lost power, the copy was interrupted).
//! Reading goes front to back and keeps every complete frame before the cut.

use anyhow::{bail, Context, Result};
use enumset::enum_set;
use mcap::read::{MessageStream, Options};
use std::collections::HashMap;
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
    /// Video messages that could not be made sense of and were left out.
    pub unreadable: u64,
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

/// The topics of a recording's video channels. Taken from the summary at the end of the
/// file when it has one, which is a quick look; a file without one (a recording cut off
/// mid-write) is read through instead.
pub fn video_topics(path: &Path) -> Result<std::collections::BTreeSet<String>> {
    let file = File::open(path).with_context(|| format!("cannot open {}", path.display()))?;
    // SAFETY: as in read_video.
    let map = unsafe { memmap2::Mmap::map(&file) }
        .with_context(|| format!("cannot read {}", path.display()))?;
    if let Ok(Some(summary)) = mcap::Summary::read(&map) {
        if !summary.channels.is_empty() {
            return Ok(summary
                .channels
                .values()
                .filter(|c| c.schema.as_ref().is_some_and(|s| s.name == VIDEO_SCHEMA))
                .map(|c| c.topic.clone())
                .collect());
        }
    }
    let mut topics = std::collections::BTreeSet::new();
    read_video_in(&map, |frame| {
        topics.insert(frame.topic.to_string());
        Ok(())
    })?;
    Ok(topics)
}

/// What a recording's summary says about it: when its messages start and end, and its
/// video topics.
pub struct Outline {
    pub start: u64,
    pub end: u64,
    pub topics: std::collections::BTreeSet<String>,
}

/// A recording's outline from the summary at the end of the file, without reading the
/// recording. None when it has no usable summary (a recording cut off mid-write, or an
/// empty one): then only reading it through tells.
pub fn outline(path: &Path) -> Option<Outline> {
    let file = File::open(path).ok()?;
    // SAFETY: as in read_video.
    let map = unsafe { memmap2::Mmap::map(&file) }.ok()?;
    let summary = mcap::Summary::read(&map).ok()??;
    let stats = summary.stats.as_ref()?;
    if stats.message_count == 0 || summary.channels.is_empty() {
        return None;
    }
    Some(Outline {
        start: stats.message_start_time,
        end: stats.message_end_time,
        topics: summary
            .channels
            .values()
            .filter(|c| c.schema.as_ref().is_some_and(|s| s.name == VIDEO_SCHEMA))
            .map(|c| c.topic.clone())
            .collect(),
    })
}

/// As [`read_video`], for a recording already in memory. Frame positions count from the
/// start of `recording`.
pub fn read_video_in(
    recording: &[u8],
    mut on_frame: impl FnMut(Frame) -> Result<()>,
) -> Result<ReadResult> {
    if !recording.starts_with(MCAP_MAGIC) {
        bail!("this is not an MCAP recording");
    }
    let mut walk = Walk {
        whole: recording,
        video_schemas: Vec::new(),
        cameras: HashMap::new(),
        result: ReadResult::default(),
    };
    match walk.records(&recording[MCAP_MAGIC.len()..], true, &mut on_frame)? {
        Outcome::Done => Ok(walk.result),
        // Recorders normally write video uncompressed, since H.264 does not shrink. A
        // recording with compressed parts is left to the MCAP library, which unpacks
        // them; its frames then have no position in the file.
        Outcome::Compressed => read_with_library(recording, on_frame),
    }
}

/// Reads a little-endian number or a length-prefixed run of bytes off the front of a slice.
struct Fields<'a>(&'a [u8]);

impl<'a> Fields<'a> {
    fn bytes(&mut self, count: usize) -> Option<&'a [u8]> {
        if self.0.len() < count {
            return None;
        }
        let (head, rest) = self.0.split_at(count);
        self.0 = rest;
        Some(head)
    }
    fn u16(&mut self) -> Option<u16> {
        Some(u16::from_le_bytes(self.bytes(2)?.try_into().ok()?))
    }
    fn u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.bytes(4)?.try_into().ok()?))
    }
    fn u64(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.bytes(8)?.try_into().ok()?))
    }
    /// A string or blob written as a 32-bit length and then its bytes.
    fn prefixed(&mut self) -> Option<&'a [u8]> {
        let length = self.u32()? as usize;
        self.bytes(length)
    }
}

enum Outcome {
    Done,
    /// Part of the recording is compressed, which this reader does not unpack.
    Compressed,
}

/// Reads a recording record by record, straight from its bytes, so that every frame
/// handed out is a slice of the recording itself and its place in the file is known.
///
/// An MCAP file is a run of records, each a kind (one byte), a length (eight bytes) and a
/// body. Messages usually sit inside chunk records, whose body is again a run of records.
struct Walk<'a> {
    whole: &'a [u8],
    video_schemas: Vec<u16>,
    /// Channel number to topic, for the channels that carry video.
    cameras: HashMap<u16, &'a str>,
    result: ReadResult,
}

impl<'a> Walk<'a> {
    const SCHEMA: u8 = 0x03;
    const CHANNEL: u8 = 0x04;
    const MESSAGE: u8 = 0x05;
    const CHUNK: u8 = 0x06;
    /// Marks the end of the recorded data; what follows is an index of it.
    const DATA_END: u8 = 0x0f;

    fn cut_off(&mut self) {
        self.result
            .cut_off
            .get_or_insert_with(|| "the recording ends in the middle of a record".to_string());
    }

    fn records(
        &mut self,
        mut bytes: &'a [u8],
        top_level: bool,
        on_frame: &mut impl FnMut(Frame) -> Result<()>,
    ) -> Result<Outcome> {
        while !bytes.is_empty() {
            let mut header = Fields(bytes);
            let (Some(kind), Some(length)) = (header.bytes(1).map(|b| b[0]), header.u64()) else {
                self.cut_off();
                break;
            };
            let available = header.0;
            let complete = length <= available.len() as u64;
            let body = &available[..(length.min(available.len() as u64)) as usize];
            bytes = &available[body.len()..];
            match kind {
                // A chunk that was cut off still holds complete records at its start.
                Self::CHUNK if top_level => {
                    if let Outcome::Compressed = self.chunk(body, on_frame)? {
                        return Ok(Outcome::Compressed);
                    }
                }
                _ if !complete => {}
                Self::SCHEMA => self.schema(body),
                Self::CHANNEL => self.channel(body),
                Self::MESSAGE => self.message(body, on_frame)?,
                Self::DATA_END if top_level => break,
                _ => {}
            }
            if !complete {
                self.cut_off();
                break;
            }
        }
        Ok(Outcome::Done)
    }

    fn chunk(
        &mut self,
        body: &'a [u8],
        on_frame: &mut impl FnMut(Frame) -> Result<()>,
    ) -> Result<Outcome> {
        let mut fields = Fields(body);
        // Start time, end time, unpacked size (u64 each) and checksum (u32) come first.
        let compression = fields.bytes(28).and_then(|_| fields.prefixed());
        let (Some(compression), Some(_records_length)) = (compression, fields.u64()) else {
            self.cut_off();
            return Ok(Outcome::Done);
        };
        if !compression.is_empty() {
            return Ok(Outcome::Compressed);
        }
        self.records(fields.0, false, on_frame)
    }

    fn schema(&mut self, body: &'a [u8]) {
        let mut fields = Fields(body);
        if let (Some(id), Some(name)) = (fields.u16(), fields.prefixed()) {
            if name == VIDEO_SCHEMA.as_bytes() {
                self.video_schemas.push(id);
            }
        }
    }

    fn channel(&mut self, body: &'a [u8]) {
        let mut fields = Fields(body);
        if let (Some(id), Some(schema), Some(topic)) =
            (fields.u16(), fields.u16(), fields.prefixed())
        {
            if let (true, Ok(topic)) = (
                self.video_schemas.contains(&schema),
                std::str::from_utf8(topic),
            ) {
                self.cameras.insert(id, topic);
            }
        }
    }

    fn message(
        &mut self,
        body: &'a [u8],
        on_frame: &mut impl FnMut(Frame) -> Result<()>,
    ) -> Result<()> {
        let mut fields = Fields(body);
        // Channel, then a sequence number, the recorded time and the publish time.
        let (Some(channel), Some(_sequence), Some(log_time), Some(_publish_time)) =
            (fields.u16(), fields.u32(), fields.u64(), fields.u64())
        else {
            return Ok(());
        };
        let Some(topic) = self.cameras.get(&channel) else {
            return Ok(());
        };
        let Some(video) = parse_video(fields.0) else {
            self.result.unreadable += 1;
            return Ok(());
        };
        if video.data.is_empty() {
            return Ok(());
        }
        self.result.frames += 1;
        on_frame(Frame {
            topic,
            log_time,
            format: &video.format.to_ascii_lowercase(),
            data: video.data,
            position: Some(video.data.as_ptr() as u64 - self.whole.as_ptr() as u64),
        })
    }
}

/// Reads a recording through the MCAP library, which unpacks compressed parts. Frames
/// come out as copies, so they have no position in the file.
fn read_with_library(
    recording: &[u8],
    mut on_frame: impl FnMut(Frame) -> Result<()>,
) -> Result<ReadResult> {
    let stream = MessageStream::new_with_options(recording, enum_set!(Options::IgnoreEndMagic))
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
        let Some(video) = parse_video(&message.data) else {
            result.unreadable += 1;
            continue;
        };
        if video.data.is_empty() {
            continue;
        }
        result.frames += 1;
        on_frame(Frame {
            topic: &message.channel.topic,
            log_time: message.log_time,
            format: &video.format.to_ascii_lowercase(),
            data: video.data,
            position: None,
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

    /// A recording with one camera and one other topic, written as a recorder would.
    fn recording(compression: Option<mcap::Compression>, frames: &[&[u8]]) -> Vec<u8> {
        let mut bytes = Vec::new();
        let mut writer = mcap::WriteOptions::new()
            .compression(compression)
            // Small chunks, so a cut lands with whole chunks before it.
            .chunk_size(Some(64))
            .create(std::io::Cursor::new(&mut bytes))
            .unwrap();
        let video = writer.add_schema(VIDEO_SCHEMA, "protobuf", &[]).unwrap();
        let other = writer
            .add_schema("something.Else", "protobuf", &[])
            .unwrap();
        let camera = writer
            .add_channel(video, "front_video", "protobuf", &Default::default())
            .unwrap();
        let noise = writer
            .add_channel(other, "noise", "protobuf", &Default::default())
            .unwrap();
        for (i, data) in frames.iter().enumerate() {
            let time = 1000 + i as u64;
            let header = |channel_id| mcap::records::MessageHeader {
                channel_id,
                sequence: i as u32,
                log_time: time,
                publish_time: time,
            };
            let mut message = CompressedVideo::new();
            message.data = data.to_vec();
            message.format = "H264".into();
            writer
                .write_to_known_channel(&header(camera), &message.write_to_bytes().unwrap())
                .unwrap();
            writer
                .write_to_known_channel(&header(noise), b"not video")
                .unwrap();
        }
        writer.finish().unwrap();
        drop(writer);
        bytes
    }

    /// A frame as read: its time, its bytes and its position in the recording.
    type Read = (u64, Vec<u8>, Option<u64>);

    fn frames_of(recording: &[u8]) -> (Vec<Read>, ReadResult) {
        let mut frames = Vec::new();
        let result = read_video_in(recording, |frame| {
            assert_eq!((frame.topic, frame.format), ("front_video", "h264"));
            frames.push((frame.log_time, frame.data.to_vec(), frame.position));
            Ok(())
        })
        .unwrap();
        (frames, result)
    }

    const FRAMES: [&[u8]; 4] = [
        b"first frame, long enough to fill a chunk on its own ............",
        b"second",
        b"third frame",
        b"fourth",
    ];

    #[test]
    fn frames_are_found_where_they_lie_in_the_recording() {
        let recording = recording(None, &FRAMES);
        let (frames, result) = frames_of(&recording);
        assert_eq!(
            (result.frames, result.cut_off, result.unreadable),
            (4, None, 0)
        );
        for (i, (time, data, position)) in frames.iter().enumerate() {
            assert_eq!((*time, data.as_slice()), (1000 + i as u64, FRAMES[i]));
            let at =
                position.expect("an uncompressed recording gives every frame's position") as usize;
            assert_eq!(&recording[at..at + data.len()], FRAMES[i]);
        }
    }

    #[test]
    fn compressed_recordings_give_the_same_frames_without_positions() {
        let (frames, result) = frames_of(&recording(Some(mcap::Compression::Zstd), &FRAMES));
        assert_eq!((result.frames, result.cut_off), (4, None));
        for (i, (time, data, position)) in frames.iter().enumerate() {
            assert_eq!(
                (*time, data.as_slice(), *position),
                (1000 + i as u64, FRAMES[i], None)
            );
        }
    }

    #[test]
    fn a_cut_off_recording_keeps_the_frames_before_the_cut() {
        let whole = recording(None, &FRAMES);
        let (all, _) = frames_of(&whole);
        // Cut in the middle of the last frame's bytes.
        let cut = all[3].2.unwrap() as usize + 2;
        let (frames, result) = frames_of(&whole[..cut]);
        assert!(result.cut_off.is_some());
        assert_eq!(
            frames.iter().map(|f| f.1.as_slice()).collect::<Vec<_>>(),
            &FRAMES[..3]
        );
    }

    #[test]
    fn a_video_message_that_cannot_be_read_is_counted_and_passed_over() {
        let mut recording = recording(None, &FRAMES);
        // Break the second frame's message: its protobuf says more bytes follow than do.
        let (all, _) = frames_of(&recording);
        let length_byte = all[1].2.unwrap() as usize - 1;
        assert_eq!(recording[length_byte] as usize, FRAMES[1].len());
        recording[length_byte] = 200;
        let (frames, result) = frames_of(&recording);
        assert_eq!((result.frames, result.unreadable), (3, 1));
        assert_eq!(
            frames.iter().map(|f| f.1.as_slice()).collect::<Vec<_>>(),
            [FRAMES[0], FRAMES[2], FRAMES[3]]
        );
    }

    #[test]
    fn not_a_recording() {
        assert!(read_video_in(b"hello", |_| Ok(())).is_err());
    }

    #[test]
    fn video_topics_come_from_the_summary_or_from_reading_a_cut_off_file() {
        let whole = recording(None, &[&[0, 0, 1, 0x65, 1], &[0, 0, 1, 0x41, 2]]);
        let dir = tempfile::tempdir().unwrap();
        let complete = dir.path().join("complete.mcap");
        std::fs::write(&complete, &whole).unwrap();
        // Cut before the summary: the file has to be read to find its cameras.
        let cut = dir.path().join("cut.mcap");
        std::fs::write(&cut, &whole[..whole.len() * 2 / 3]).unwrap();
        assert!(mcap::Summary::read(&whole).unwrap().is_some());
        for path in [&complete, &cut] {
            let topics = video_topics(path).unwrap();
            assert_eq!(
                topics.into_iter().collect::<Vec<_>>(),
                ["front_video"],
                "{path:?}"
            );
        }
    }
}
