//! Re-encodes a camera's H.264 frames with x264 or x265 and writes them into an MP4.
//!
//! Each frame keeps the time the copying writer (`mp4out`) would give it, so a pause stays
//! a pause and the frame times match a copied video's to the tick. Frames are decoded,
//! encoded and written as they arrive; only the encoders' own look-ahead is held in memory.

use crate::mp4out::{self, VideoInfo, TIMESCALE};
use crate::reencode::{Codec, Reencode};
use anyhow::{Context as _, Result};
use ff::codec::threading;
use ff::format::Pixel;
use ffmpeg_next as ff;
use std::collections::HashMap;
use std::path::Path;

/// Frame rate given to the encoder when a part has a single frame, so no spacing is known.
const FALLBACK_FPS: i32 = 10;

/// Writes one MP4 part. The decoder and encoder belong to the part, so every part starts
/// with a keyframe of its own and is flushed when it is finished.
pub struct Reencoder {
    settings: Reencode,
    /// Threads the decoder and the encoder may each use; 0 lets them use every core.
    threads: usize,
    /// The size the encoder is given; even, and no taller than `max_height`.
    out_width: u32,
    out_height: u32,
    decoder: ff::decoder::Video,
    /// Built from the first decoded picture, when it needs resizing or another layout.
    scaler: Option<ff::software::scaling::Context>,
    /// The input every picture must match; set by the first decoded picture.
    input: Option<(Pixel, u32, u32)>,
    output: ff::format::context::Output,
    /// Opened on the second decoded picture, when the camera's frame spacing is known.
    encoder: Option<ff::encoder::Video>,
    stream_time_base: ff::Rational,
    start: u64,
    first_ns: Option<u64>,
    /// Pictures decoded only to reach the start asked for.
    before_start: u64,
    last_at: Option<i64>,
    /// The newest decoded picture waits for the next one: its duration is the gap to it.
    held: Option<ff::frame::Video>,
    /// How long each picture inside the encoder is shown, by its time. The encoders do
    /// not reliably hand this back, and the MP4 needs it for the last frame.
    durations: HashMap<i64, i64>,
    frames_in: u64,
    frames_encoded: u64,
    packets: u64,
    bytes: u64,
    largest_packet: u64,
    largest_input: u64,
    since_keyframe: u64,
    longest_gop: u64,
}

impl Reencoder {
    pub fn create(
        path: &Path,
        parameter_sets: &[u8],
        info: &VideoInfo,
        start: u64,
        settings: Reencode,
        threads: usize,
    ) -> Result<Self> {
        let codec = ff::decoder::find(info.format.codec_id())
            .with_context(|| format!("this build has no {} decoder", info.format.label()))?;
        let mut context = ff::codec::context::Context::new_with_codec(codec);
        // A keyframe without its parameter sets can still be decoded from these.
        context.set_extradata(Some(parameter_sets));
        context.set_threading(threading::Config {
            kind: threading::Type::Frame,
            count: threads,
        });
        let decoder = context.decoder().video()?;
        let (out_width, out_height) = output_size(info.width, info.height, settings.max_height);
        let output = ff::format::output_as(path, "mp4")
            .with_context(|| format!("cannot create {}", path.display()))?;
        Ok(Self {
            settings,
            threads,
            out_width,
            out_height,
            decoder,
            scaler: None,
            input: None,
            output,
            encoder: None,
            stream_time_base: (1, TIMESCALE).into(),
            start,
            first_ns: None,
            before_start: 0,
            last_at: None,
            held: None,
            durations: HashMap::new(),
            frames_in: 0,
            frames_encoded: 0,
            packets: 0,
            bytes: 0,
            largest_packet: 0,
            largest_input: 0,
            since_keyframe: 0,
            longest_gop: 0,
        })
    }

    /// Starts the video at `time` (nanoseconds, the clock `write` is given): frames before
    /// it are decoded, so the pictures from `time` on can be, but not encoded. Call before
    /// the first `write`.
    pub fn play_from(&mut self, time: u64) {
        self.first_ns = Some(time);
    }

    /// Takes one recorded frame, shown at `log_time` (nanoseconds), in playing order.
    pub fn write(&mut self, log_time: u64, frame: &[u8], keyframe: bool) -> Result<()> {
        let first = *self.first_ns.get_or_insert(log_time);
        let time_base = (1, TIMESCALE).into();
        let mut at = if log_time >= first {
            mp4out::ticks(time_base, log_time - first)
        } else {
            -mp4out::ticks(time_base, first - log_time)
        };
        if let Some(previous) = self.last_at {
            at = at.max(previous + 1);
        }
        self.last_at = Some(at);
        self.frames_in += 1;
        self.largest_input = self.largest_input.max(frame.len() as u64);
        if keyframe {
            self.longest_gop = self.longest_gop.max(self.since_keyframe);
            self.since_keyframe = 0;
        }
        self.since_keyframe += 1;

        let mut packet = ff::Packet::copy(frame);
        packet.set_pts(Some(at));
        packet.set_dts(Some(at));
        if keyframe {
            packet.set_flags(ff::codec::packet::Flags::KEY);
        }
        // A frame the decoder refuses is left out and counted when the part is finished.
        let _ = self.decoder.send_packet(&packet);
        self.take_decoded()
    }

    pub fn frames(&self) -> u64 {
        self.frames_in
    }

    /// Encoded bytes written so far (the file is slightly larger).
    pub fn bytes(&self) -> u64 {
        self.bytes
    }

    /// Whether the part should end before the keyframe about to be written, to stay under
    /// `limit`. What the encoder still holds is not written yet, and the next keyframe may
    /// be a whole group of frames away, so room is kept for both, each frame counted at the
    /// largest size written so far.
    pub fn would_pass(&self, limit: u64) -> bool {
        if self.frames_in == 0 {
            return false;
        }
        let in_flight = self.frames_in.saturating_sub(self.packets);
        let group = self.longest_gop.max(self.since_keyframe);
        let per_frame = if self.largest_packet > 0 {
            self.largest_packet
        } else {
            self.largest_input
        };
        self.bytes
            .saturating_add((in_flight + group).saturating_mul(per_frame))
            > limit
    }

    /// Flushes the decoder and encoder and completes the file. Returns how many frames
    /// could not be decoded and so are not in the video.
    pub fn finish(mut self, frame_spacing_ns: u64) -> Result<u64> {
        let _ = self.decoder.send_eof();
        self.take_decoded()?;
        if let Some(last) = self.held.take() {
            let duration = mp4out::ticks((1, TIMESCALE).into(), frame_spacing_ns).max(1);
            self.encode(last, duration)?;
        }
        if self.encoder.is_none() {
            // Nothing could be decoded; the file still has to be a valid, empty video.
            self.open_encoder(FALLBACK_FPS, None)?;
        }
        let encoder = self.encoder.as_mut().expect("encoder was just opened");
        encoder.send_eof().context("cannot finish the video")?;
        self.write_packets()?;
        self.output
            .write_trailer()
            .context("cannot finish the MP4 file")?;
        Ok(self
            .frames_in
            .saturating_sub(self.frames_encoded + self.before_start))
    }

    fn take_decoded(&mut self) -> Result<()> {
        loop {
            let mut picture = ff::frame::Video::empty();
            match self.decoder.receive_frame(&mut picture) {
                Ok(()) => {}
                // No picture ready yet, or all of them out.
                Err(ff::Error::Eof) => return Ok(()),
                Err(ff::Error::Other { errno }) if errno == ff::util::error::EAGAIN => {
                    return Ok(())
                }
                // A damaged frame: the pictures after it still come, so keep taking them.
                // Frames that gave no picture are counted when the part is finished.
                Err(_) => continue,
            }
            let Some(pts) = picture.pts() else {
                continue;
            };
            if pts < 0 {
                // Before the start asked for (see play_from): needed only to decode from.
                self.before_start += 1;
                continue;
            }
            let shape = (picture.format(), picture.width(), picture.height());
            if *self.input.get_or_insert(shape) != shape {
                // Settings changes start a new part before this point, so this is damage.
                continue;
            }
            if let Some(previous) = self.held.take() {
                let previous_pts = previous.pts().expect("held pictures have a time");
                if pts <= previous_pts {
                    self.held = Some(previous);
                    continue;
                }
                self.encode(previous, pts - previous_pts)?;
            }
            self.held = Some(picture);
        }
    }

    /// Encodes one picture, shown for `duration` ticks.
    fn encode(&mut self, mut picture: ff::frame::Video, duration: i64) -> Result<()> {
        if self.encoder.is_none() {
            let fps = (TIMESCALE as i64 / duration).clamp(1, 240) as i32;
            self.open_encoder(fps, Some(&picture))?;
        }
        if let Some(scaler) = self.scaler.as_mut() {
            let mut scaled = ff::frame::Video::empty();
            scaler.run(&picture, &mut scaled)?;
            scaled.set_pts(picture.pts());
            picture = scaled;
        }
        self.durations
            .insert(picture.pts().expect("pictures have a time"), duration);
        picture.set_kind(ff::picture::Type::None);
        let encoder = self.encoder.as_mut().expect("encoder is open");
        encoder
            .send_frame(&picture)
            .context("cannot encode the video")?;
        self.frames_encoded += 1;
        self.write_packets()
    }

    /// Opens the encoder and starts the MP4. `picture` is the first decoded picture; None
    /// when nothing could be decoded.
    fn open_encoder(&mut self, fps: i32, picture: Option<&ff::frame::Video>) -> Result<()> {
        let (name, label) = match self.settings.codec {
            Codec::H264 => ("libx264", "H.264"),
            Codec::H265 => ("libx265", "H.265"),
        };
        let codec = ff::encoder::find_by_name(name)
            .with_context(|| format!("this build has no {label} encoder"))?;
        // The encoders take 4:2:0 as decoded (limited or full range); anything else is
        // converted.
        let format = match picture.map(|p| p.format()) {
            Some(format @ (Pixel::YUV420P | Pixel::YUVJ420P)) => format,
            _ => Pixel::YUV420P,
        };
        if let Some(picture) = picture {
            let same_size =
                (picture.width(), picture.height()) == (self.out_width, self.out_height);
            if !same_size || picture.format() != format {
                self.scaler = Some(ff::software::scaling::Context::get(
                    picture.format(),
                    picture.width(),
                    picture.height(),
                    format,
                    self.out_width,
                    self.out_height,
                    ff::software::scaling::Flags::BICUBIC,
                )?);
            }
        }
        let mut context = ff::codec::context::Context::new_with_codec(codec)
            .encoder()
            .video()?;
        context.set_width(self.out_width);
        context.set_height(self.out_height);
        context.set_format(format);
        // Frame times are the recorded ones, not a fixed rate; the rate only guides the
        // encoder's decisions.
        context.set_time_base((1, TIMESCALE));
        context.set_frame_rate(Some((fps, 1)));
        if let Some(picture) = picture {
            context.set_colorspace(picture.color_space());
            context.set_color_range(picture.color_range());
            context.set_color_primaries(picture.color_primaries());
            context.set_color_transfer_characteristic(picture.color_transfer_characteristic());
        }
        // MP4 keeps the parameter sets once, in the header (avcC / hvcC).
        context.set_flags(ff::codec::Flags::GLOBAL_HEADER);
        context.set_threading(threading::Config {
            kind: threading::Type::Frame,
            // FFmpeg hands this count to x265 as its number of frame threads, which x265
            // caps; x265 gets its budget through `pools` below instead.
            count: match self.settings.codec {
                Codec::H264 => self.threads,
                Codec::H265 => 0,
            },
        });
        let mut options = ff::Dictionary::new();
        options.set("crf", &self.settings.crf.to_string());
        options.set("preset", self.settings.effort);
        if self.settings.codec == Codec::H265 {
            // x265 lets the frames after a keyframe lean on frames before it ("open" groups),
            // so playing from that keyframe, as after a jump in a player, fails. x264 keeps
            // groups closed already.
            // x265's thread pool: its share of the computer's cores.
            let pools = match self.threads {
                0 => String::new(),
                n => format!(":pools={n}"),
            };
            options.set("x265-params", &format!("open-gop=0{pools}"));
        }
        let encoder = context
            .open_as_with(codec, options)
            .with_context(|| format!("cannot start the {label} encoder"))?;

        {
            let mut stream = self.output.add_stream(codec)?;
            stream.set_time_base((1, TIMESCALE));
            stream.set_parameters(&encoder);
            if self.settings.codec == Codec::H265 {
                // QuickTime and Apple players open H.265 in MP4 only when tagged hvc1.
                // SAFETY: the stream was just created by FFmpeg and owns `codecpar`.
                unsafe {
                    (*(*stream.as_mut_ptr()).codecpar).codec_tag = u32::from_le_bytes(*b"hvc1");
                }
            }
        }
        self.output.set_metadata(mp4out::start_metadata(self.start));
        self.output
            .write_header()
            .context("cannot start the MP4 file")?;
        self.stream_time_base = self
            .output
            .stream(0)
            .context("MP4 has no video stream")?
            .time_base();
        self.encoder = Some(encoder);
        Ok(())
    }

    fn write_packets(&mut self) -> Result<()> {
        let encoder = self.encoder.as_mut().expect("encoder is open");
        let mut packet = ff::Packet::empty();
        loop {
            match encoder.receive_packet(&mut packet) {
                Ok(()) => {}
                Err(ff::Error::Eof) => return Ok(()),
                Err(ff::Error::Other { errno }) if errno == ff::util::error::EAGAIN => {
                    return Ok(())
                }
                Err(e) => return Err(e).context("cannot encode the video"),
            }
            packet.set_stream(0);
            if let Some(duration) = packet.pts().and_then(|pts| self.durations.remove(&pts)) {
                packet.set_duration(duration);
            }
            packet.rescale_ts((1, TIMESCALE), self.stream_time_base);
            let size = packet.size() as u64;
            packet
                .write_interleaved(&mut self.output)
                .context("cannot write to the MP4 file")?;
            self.packets += 1;
            self.bytes += size;
            self.largest_packet = self.largest_packet.max(size);
        }
    }
}

/// The picture size to encode: no taller than `max_height`, same shape, both sides even
/// because 4:2:0 video halves them for colour.
fn output_size(width: u32, height: u32, max_height: Option<u32>) -> (u32, u32) {
    let even = |n: u32| (n & !1).max(2);
    match max_height {
        Some(max) if height > max => {
            let new_height = even(max);
            let new_width = (u64::from(width) * u64::from(new_height) + u64::from(height) / 2)
                / u64::from(height);
            (even(new_width as u32), new_height)
        }
        _ => (even(width), even(height)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pictures_shrink_to_the_height_asked_for_and_keep_even_sides() {
        assert_eq!(output_size(1920, 1080, Some(720)), (1280, 720));
        assert_eq!(output_size(640, 512, Some(480)), (600, 480));
        assert_eq!(output_size(641, 481, None), (640, 480));
        assert_eq!(output_size(1280, 720, Some(1080)), (1280, 720));
        assert_eq!(output_size(1001, 1000, Some(333)), (332, 332));
    }
}
