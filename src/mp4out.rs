//! Writes H.264 or H.265 frames into an MP4 file with FFmpeg, without re-encoding them.
//!
//! Frames go to disk as they arrive, so memory use does not grow with the video's length,
//! and FFmpeg switches to 64-bit sizes by itself when a file passes 4 GB.

use crate::timeutil;
use crate::video::Format;
use anyhow::{bail, Context, Result};
use ffmpeg_next as ff;
use ffmpeg_next::ffi;
use std::path::Path;

/// Ticks per second for frame times in the MP4. 90 000 is the usual video clock and is
/// fine enough for any camera frame rate.
pub(crate) const TIMESCALE: i32 = 90_000;

/// Starts the `comment` of every MP4 this program writes, followed by the exact time the
/// first frame was recorded.
pub const STARTED: &str = "recording started ";

/// The metadata that says when a video starts. `creation_time` is what players show, but
/// an MP4 header holds whole seconds only; the comment keeps the nanoseconds, so videos of
/// different cameras line up exactly when played together.
pub fn start_metadata(start: u64) -> ff::Dictionary<'static> {
    let mut metadata = ff::Dictionary::new();
    metadata.set("creation_time", &timeutil::iso(start));
    metadata.set("comment", &format!("{STARTED}{}", timeutil::exact(start)));
    metadata
}

/// When a video starts, from the metadata above, or from `creation_time` alone for an MP4
/// written by another program.
pub fn start_of(metadata: &ff::DictionaryRef) -> Option<u64> {
    metadata
        .get("comment")
        .and_then(|text| text.strip_prefix(STARTED))
        .and_then(timeutil::parse_exact)
        .or_else(|| {
            metadata
                .get("creation_time")
                .and_then(|text| timeutil::parse(text).ok())
        })
}
#[derive(Clone)]
pub struct VideoInfo {
    pub format: Format,
    pub width: u32,
    pub height: u32,
    /// The stream reorders frames. Recorded times are in arrival order, so such a stream
    /// would play with wrong timing; the converter refuses it. Camera encoders normally do
    /// not do this.
    pub reorders_frames: bool,
}

/// Decodes one keyframe to learn the picture size, which the MP4 header must state.
pub fn probe(format: Format, keyframe: &[u8]) -> Result<VideoInfo> {
    let codec = ff::decoder::find(format.codec_id())
        .with_context(|| format!("this build has no {} decoder", format.label()))?;
    let mut decoder = ff::codec::context::Context::new_with_codec(codec)
        .decoder()
        .video()?;
    decoder.send_packet(&ff::Packet::copy(keyframe))?;
    decoder.send_eof()?;
    let mut frame = ff::frame::Video::empty();
    // The size is known once the keyframe's headers are read, even if no picture comes out.
    let _ = decoder.receive_frame(&mut frame);
    let (width, height) = (decoder.width(), decoder.height());
    if width == 0 || height == 0 {
        bail!("could not read the picture size from the video");
    }
    Ok(VideoInfo {
        format,
        width,
        height,
        reorders_frames: decoder.has_b_frames(),
    })
}

/// Nanoseconds as ticks of `time_base`, rounded to the nearest tick.
pub(crate) fn ticks(time_base: ff::Rational, ns: u64) -> i64 {
    let (num, den) = (
        time_base.numerator() as i128,
        time_base.denominator() as i128,
    );
    ((ns as i128 * den + num * 500_000_000) / (num * 1_000_000_000)) as i64
}

pub struct Mp4Writer {
    output: ff::format::context::Output,
    time_base: ff::Rational,
    first_ns: Option<u64>,
    /// The newest frame is held back until the next one arrives, because a frame's
    /// display time is the gap to the frame after it.
    pending: Option<(ff::Packet, i64)>,
    frames: u64,
    bytes: u64,
}

impl Mp4Writer {
    /// `parameter_sets` is the stream's parameter sets in Annex-B form. `start` is when the
    /// first frame was recorded (nanoseconds since 1970 UTC); it goes into the file's
    /// `creation_time`. An MP4 header holds whole seconds only, so the sub-second part of
    /// `start` is lost and a reader gets the start rounded down to the second.
    pub fn create(
        path: &Path,
        parameter_sets: &[u8],
        info: &VideoInfo,
        start: u64,
    ) -> Result<Self> {
        // The format is named because the file is written under a temporary name.
        let mut output = ff::format::output_as(path, "mp4")
            .with_context(|| format!("cannot create {}", path.display()))?;
        {
            let mut stream = output.add_stream(None::<ff::Codec>)?;
            stream.set_time_base((1, TIMESCALE));
            // SAFETY: the stream was just created by FFmpeg and owns `codecpar`. The
            // parameter-set buffer is allocated with FFmpeg's allocator, with the padding
            // FFmpeg requires, and ownership passes to the stream, which frees it.
            unsafe {
                let par = (*stream.as_mut_ptr()).codecpar;
                (*par).codec_type = ffi::AVMediaType::AVMEDIA_TYPE_VIDEO;
                (*par).codec_id = info.format.codec_id().into();
                (*par).codec_tag = u32::from_le_bytes(info.format.tag());
                (*par).width = info.width as i32;
                (*par).height = info.height as i32;
                let padded = parameter_sets.len() + ffi::AV_INPUT_BUFFER_PADDING_SIZE as usize;
                let buffer = ffi::av_mallocz(padded) as *mut u8;
                if buffer.is_null() {
                    bail!("out of memory");
                }
                std::ptr::copy_nonoverlapping(
                    parameter_sets.as_ptr(),
                    buffer,
                    parameter_sets.len(),
                );
                (*par).extradata = buffer;
                (*par).extradata_size = parameter_sets.len() as i32;
            }
        }
        // Metadata has to be in place before the header is written.
        output.set_metadata(start_metadata(start));
        output.write_header().context("cannot start the MP4 file")?;
        // FFmpeg may adjust the clock when it writes the header; use what it settled on.
        let time_base = output
            .stream(0)
            .context("MP4 has no video stream")?
            .time_base();
        Ok(Self {
            output,
            time_base,
            first_ns: None,
            pending: None,
            frames: 0,
            bytes: 0,
        })
    }

    fn ticks(&self, ns: u64) -> i64 {
        ticks(self.time_base, ns)
    }

    /// Adds one frame, shown at `log_time` (nanoseconds). Frames must arrive in playing
    /// order; a time that does not move forward is nudged to the next tick.
    pub fn write(&mut self, log_time: u64, frame: &[u8], keyframe: bool) -> Result<()> {
        let first = *self.first_ns.get_or_insert(log_time);
        // Frames before the playing start get negative times; FFmpeg turns that into an
        // edit list, so they are decoded but not shown.
        let mut at = if log_time >= first {
            self.ticks(log_time - first)
        } else {
            -self.ticks(first - log_time)
        };
        if let Some((mut previous, previous_at)) = self.pending.take() {
            at = at.max(previous_at + 1);
            previous.set_duration(at - previous_at);
            previous
                .write_interleaved(&mut self.output)
                .context("cannot write to the MP4 file")?;
        }
        let mut packet = ff::Packet::copy(frame);
        packet.set_stream(0);
        packet.set_pts(Some(at));
        packet.set_dts(Some(at));
        if keyframe {
            packet.set_flags(ff::codec::packet::Flags::KEY);
        }
        self.pending = Some((packet, at));
        self.frames += 1;
        self.bytes += frame.len() as u64;
        Ok(())
    }

    /// Plays the video from `time` (nanoseconds, the clock `write` is given): frames before
    /// it are kept, because the frames at `time` are decoded from them, but players start
    /// at `time` (the MP4's edit list says so). Call before the first `write`.
    pub fn play_from(&mut self, time: u64) {
        self.first_ns = Some(time);
    }

    pub fn frames(&self) -> u64 {
        self.frames
    }

    /// Video bytes written so far (the file is slightly larger).
    pub fn bytes(&self) -> u64 {
        self.bytes
    }

    /// Completes the file. Without this call the file is not playable. `frame_spacing_ns`
    /// is the camera's normal time between frames; the last frame is shown that long (a
    /// pause before it in the recording says nothing about how long it should stay).
    pub fn finish(mut self, frame_spacing_ns: u64) -> Result<()> {
        if let Some((mut last, _)) = self.pending.take() {
            last.set_duration(self.ticks(frame_spacing_ns).max(1));
            last.write_interleaved(&mut self.output)
                .context("cannot write to the MP4 file")?;
        }
        self.output
            .write_trailer()
            .context("cannot finish the MP4 file")?;
        Ok(())
    }
}
