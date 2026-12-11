//! Reads the H.264 frames of an MP4 file back out, in the form a recording's frames have,
//! so the same code can play both.
//!
//! An MP4 stores each frame as length-prefixed units ("AVCC") and keeps the parameter sets
//! (SPS and PPS) once, in the stream header. Frames handed out here are Annex-B (units
//! separated by 00 00 00 01) and every keyframe carries its parameter sets.

use crate::{h264, h265};
use anyhow::{bail, Context, Result};
use ffmpeg_next as ff;
use std::path::Path;

pub struct Mp4Frame<'a> {
    /// Nanoseconds since 1970 UTC when the file says when it starts, else nanoseconds
    /// from the first frame.
    pub time: u64,
    pub keyframe: bool,
    /// The frame in Annex-B form, like a recording's frames.
    pub data: &'a [u8],
}

pub struct Mp4Info {
    pub width: u32,
    pub height: u32,
    pub frames: u64,
    /// When the video starts playing, if the file says: exact for MP4s this program writes
    /// (see `mp4out::start_metadata`), whole seconds for others.
    pub start: Option<u64>,
}

/// When an MP4's video starts playing, without reading its frames (see `Mp4Info::start`).
pub fn start_of(path: &Path) -> Result<Option<u64>> {
    let input = ff::format::input(path)
        .with_context(|| format!("cannot open {}; is it a video file?", path.display()))?;
    Ok(crate::mp4out::start_of(&input.metadata()))
}

const START_CODE: [u8; 4] = [0, 0, 0, 1];

/// How the file stores its frames, from the stream header.
#[derive(Clone)]
pub struct Layout {
    /// Bytes of the length in front of each unit; None when frames are already Annex-B.
    length_size: Option<usize>,
    /// The stream's parameter sets in Annex-B form.
    parameter_sets: Vec<u8>,
    h265: bool,
}

impl Layout {
    /// Turns one stored sample into a frame as a recording would hold it: Annex-B, with the
    /// stream's parameter sets in front of a keyframe that lacks them. `out` is cleared
    /// first. Returns whether it is a keyframe, or None when the sample holds no unit.
    pub fn frame(&self, sample: &[u8], out: &mut Vec<u8>) -> Option<bool> {
        out.clear();
        match self.length_size {
            Some(length_size) => avcc_to_annexb(sample, length_size, out),
            None => out.extend_from_slice(sample),
        }
        if out.is_empty() {
            return None;
        }
        let (keyframe, has_sets) = if self.h265 {
            (h265::is_keyframe(out), h265::parameter_sets(out).is_some())
        } else {
            (h264::is_keyframe(out), h264::parameter_sets(out).is_some())
        };
        if keyframe && !has_sets {
            out.splice(0..0, self.parameter_sets.iter().copied());
        }
        Some(keyframe)
    }

    /// The video format's short name, as a recording gives it.
    pub fn format(&self) -> &'static str {
        if self.h265 {
            "h265"
        } else {
            "h264"
        }
    }

    /// What a decoder calls the stream of a frame made by `frame` (see `h264::codec_string`).
    pub fn codec_string(&self, frame: &[u8]) -> Option<String> {
        if self.h265 {
            h265::codec_string(frame)
        } else {
            h264::codec_string(frame)
        }
    }
}

/// Reads the stream header: an `avcC` or `hvcC` record (the usual MP4 forms) or Annex-B
/// parameter sets.
fn read_layout(extradata: &[u8], h265: bool) -> Result<Layout> {
    if extradata.starts_with(&[0, 0, 1]) || extradata.starts_with(&START_CODE) {
        return Ok(Layout {
            length_size: None,
            parameter_sets: extradata.to_vec(),
            h265,
        });
    }
    let damaged = || "the video's header is damaged";
    if h265 {
        // hvcC: 21 bytes of stream description, then 6 reserved bits + length size - 1, the
        // number of arrays, and per array: the unit type, a 2-byte count, and the units,
        // each with a 2-byte length. The arrays come in the order VPS, SPS, PPS.
        let Some(([1, .., size, arrays], mut rest)) = extradata.split_at_checked(23) else {
            bail!(damaged());
        };
        let mut parameter_sets = Vec::new();
        for _ in 0..*arrays {
            let [_, high, low, tail @ ..] = rest else {
                bail!(damaged());
            };
            rest = tail;
            for _ in 0..u16::from_be_bytes([*high, *low]) {
                let [high, low, tail @ ..] = rest else {
                    bail!(damaged());
                };
                let len = usize::from(u16::from_be_bytes([*high, *low]));
                if tail.len() < len {
                    bail!(damaged());
                }
                parameter_sets.extend_from_slice(&START_CODE);
                parameter_sets.extend_from_slice(&tail[..len]);
                rest = &tail[len..];
            }
        }
        return Ok(Layout {
            length_size: Some(usize::from(size & 3) + 1),
            parameter_sets,
            h265,
        });
    }
    // avcC: version, profile, compatibility, level, 6 reserved bits + length size - 1,
    // 3 reserved bits + SPS count, the SPSs, PPS count, the PPSs. Each set has a 2-byte length.
    let [1, _, _, _, size, rest @ ..] = extradata else {
        bail!(damaged());
    };
    let length_size = usize::from(size & 3) + 1;
    let mut rest = rest;
    let mut parameter_sets = Vec::new();
    let mut take_sets = |count: usize, rest: &mut &[u8]| -> Result<()> {
        for _ in 0..count {
            let [high, low, tail @ ..] = *rest else {
                bail!(damaged());
            };
            let len = usize::from(u16::from_be_bytes([*high, *low]));
            if tail.len() < len {
                bail!(damaged());
            }
            parameter_sets.extend_from_slice(&START_CODE);
            parameter_sets.extend_from_slice(&tail[..len]);
            *rest = &tail[len..];
        }
        Ok(())
    };
    let [sps_count, tail @ ..] = rest else {
        bail!(damaged());
    };
    rest = tail;
    take_sets(usize::from(sps_count & 0x1f), &mut rest)?;
    let [pps_count, tail @ ..] = rest else {
        bail!(damaged());
    };
    rest = tail;
    take_sets(usize::from(*pps_count), &mut rest)?;
    Ok(Layout {
        length_size: Some(length_size),
        parameter_sets,
        h265,
    })
}

/// The units of one length-prefixed sample. A unit cut off at the end of the sample ends
/// the walk, so only whole units come out.
fn avcc_units(sample: &[u8], length_size: usize) -> impl Iterator<Item = &[u8]> {
    let mut rest = sample;
    std::iter::from_fn(move || loop {
        if rest.len() < length_size {
            return None;
        }
        let (prefix, tail) = rest.split_at(length_size);
        let len = prefix
            .iter()
            .fold(0usize, |len, &byte| (len << 8) | usize::from(byte));
        if len > tail.len() {
            return None;
        }
        let (unit, after) = tail.split_at(len);
        rest = after;
        if len > 0 {
            return Some(unit);
        }
    })
}

/// Appends one length-prefixed sample to `out` as Annex-B.
fn avcc_to_annexb(sample: &[u8], length_size: usize, out: &mut Vec<u8>) {
    for unit in avcc_units(sample, length_size) {
        out.extend_from_slice(&START_CODE);
        out.extend_from_slice(unit);
    }
}

/// A video stream opened for reading, with what both ways of reading it need.
struct Opened {
    input: ff::format::context::Input,
    index: usize,
    time_base: ff::Rational,
    width: u32,
    height: u32,
    layout: Layout,
    start: Option<u64>,
}

fn open_video(path: &Path) -> Result<Opened> {
    let input = ff::format::input(path)
        .with_context(|| format!("cannot open {}; is it a video file?", path.display()))?;
    let stream = input
        .streams()
        .find(|s| s.parameters().medium() == ff::media::Type::Video)
        .with_context(|| format!("{} has no video in it", path.display()))?;
    let index = stream.index();
    let time_base = stream.time_base();
    let codec = stream.parameters().id();
    if codec != ff::codec::Id::H264 && codec != ff::codec::Id::HEVC {
        bail!(
            "the video in {} is {}; only H.264 and H.265 video can be played",
            path.display(),
            codec.name()
        );
    }
    let (width, height) = {
        let video = ff::codec::context::Context::from_parameters(stream.parameters())?
            .decoder()
            .video()?;
        (video.width(), video.height())
    };
    let layout = {
        let parameters = stream.parameters();
        // SAFETY: `parameters` owns a valid AVCodecParameters for as long as it lives. When
        // `extradata` is not null it points to `extradata_size` readable bytes, which are
        // copied before `parameters` is dropped.
        let extradata = unsafe {
            let raw = parameters.as_ptr();
            if (*raw).extradata.is_null() || (*raw).extradata_size <= 0 {
                &[][..]
            } else {
                std::slice::from_raw_parts((*raw).extradata, (*raw).extradata_size as usize)
            }
        };
        read_layout(extradata, codec == ff::codec::Id::HEVC)?
    };
    let start = crate::mp4out::start_of(&input.metadata());
    Ok(Opened {
        input,
        index,
        time_base,
        width,
        height,
        layout,
        start,
    })
}

/// A packet's time in nanoseconds since 1970: `start` (when the file says its video starts
/// playing; 0 if it does not say) plus the packet's time. Frames a clip keeps only to decode
/// from come before its start, with negative times (see `Mp4Writer::play_from`).
fn nanoseconds(time_base: ff::Rational, ticks: i64, start: u64) -> u64 {
    let ns = i128::from(ticks) * i128::from(time_base.numerator()) * 1_000_000_000
        / i128::from(time_base.denominator());
    (i128::from(start) + ns).clamp(0, i128::from(u64::MAX)) as u64
}

/// Where one frame is in the file, so it can be fetched later without keeping it.
pub struct Mp4Sample {
    /// As `Mp4Frame::time`.
    pub time: u64,
    pub keyframe: bool,
    /// Cannot be decoded when playing starts at the keyframe before it (see
    /// `Format::needs_pictures_before_keyframe`).
    pub leading: bool,
    /// Where the frame's stored bytes start in the file, and how many there are.
    pub offset: u64,
    pub length: u32,
}

/// Lists where every frame of the first video in the file is, without keeping any video in
/// memory. `layout` turns the stored bytes at those places into frames (see `Layout::frame`).
pub fn index_mp4(
    path: &Path,
    mut on_sample: impl FnMut(Mp4Sample) -> Result<()>,
) -> Result<(Mp4Info, Layout)> {
    let Opened {
        mut input,
        index,
        time_base,
        width,
        height,
        layout,
        start,
    } = open_video(path)?;
    let file_length = std::fs::metadata(path)
        .with_context(|| format!("cannot read {}", path.display()))?
        .len();
    let mut frames = 0u64;
    let mut scratch = Vec::new();
    for (stream, packet) in input.packets() {
        if stream.index() != index {
            continue;
        }
        let Some(sample) = packet.data() else {
            continue;
        };
        let Some(keyframe) = layout.frame(sample, &mut scratch) else {
            continue;
        };
        // FFmpeg reports no position (a negative number) for files it cannot map this way.
        let offset = u64::try_from(packet.position())
            .ok()
            .filter(|offset| offset.saturating_add(sample.len() as u64) <= file_length)
            .with_context(|| {
                format!(
                    "{} does not say where its frames are stored",
                    path.display()
                )
            })?;
        let ticks = packet.pts().or(packet.dts()).unwrap_or(0);
        on_sample(Mp4Sample {
            time: nanoseconds(time_base, ticks, start.unwrap_or(0)),
            keyframe,
            leading: layout.h265 && crate::h265::needs_pictures_before_keyframe(&scratch),
            offset,
            length: u32::try_from(sample.len()).context("a frame is larger than 4 GB")?,
        })?;
        frames += 1;
    }
    Ok((
        Mp4Info {
            width,
            height,
            frames,
            start,
        },
        layout,
    ))
}

/// Reads every frame of the first video in the file, in file order.
pub fn read_mp4(path: &Path, mut on_frame: impl FnMut(Mp4Frame) -> Result<()>) -> Result<Mp4Info> {
    let Opened {
        mut input,
        index,
        time_base,
        width,
        height,
        layout,
        start,
    } = open_video(path)?;
    let mut frames = 0u64;
    let mut data = Vec::new();
    for (stream, packet) in input.packets() {
        if stream.index() != index {
            continue;
        }
        let Some(sample) = packet.data() else {
            continue;
        };
        let Some(keyframe) = layout.frame(sample, &mut data) else {
            continue;
        };
        let ticks = packet.pts().or(packet.dts()).unwrap_or(0);
        on_frame(Mp4Frame {
            time: nanoseconds(time_base, ticks, start.unwrap_or(0)),
            keyframe,
            data: &data,
        })?;
        frames += 1;
    }
    Ok(Mp4Info {
        width,
        height,
        frames,
        start,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn length_prefixed_units_become_annex_b() {
        let sample = [0, 0, 0, 2, 0x65, 1, 0, 0, 0, 1, 0x41];
        let mut out = Vec::new();
        avcc_to_annexb(&sample, 4, &mut out);
        assert_eq!(out, [0, 0, 0, 1, 0x65, 1, 0, 0, 0, 1, 0x41]);
        assert_eq!(h264::nal_units(&out).count(), 2);
    }

    #[test]
    fn two_byte_lengths_are_read() {
        let mut out = Vec::new();
        avcc_to_annexb(&[0, 3, 0x41, 7, 8, 0, 1, 0x06], 2, &mut out);
        assert_eq!(out, [0, 0, 0, 1, 0x41, 7, 8, 0, 0, 0, 1, 0x06]);
    }

    #[test]
    fn a_unit_cut_off_at_the_end_is_dropped() {
        let mut out = Vec::new();
        avcc_to_annexb(&[0, 0, 0, 1, 0x06, 0, 0, 0, 9, 0x41, 2], 4, &mut out);
        assert_eq!(out, [0, 0, 0, 1, 0x06]);
        out.clear();
        avcc_to_annexb(&[0, 0], 4, &mut out);
        assert!(out.is_empty());
    }

    #[test]
    fn parameter_sets_come_out_of_an_avcc_record() {
        let avcc = [
            1, 0x4d, 0x40, 0x29, 0xff, // version, profile, flags, level, length size 4
            0xe1, 0, 4, 0x67, 0x4d, 0x40, 0x29, // one SPS
            1, 0, 2, 0x68, 0xee, // one PPS
        ];
        let layout = read_layout(&avcc, false).unwrap();
        assert_eq!(layout.length_size, Some(4));
        assert_eq!(
            layout.parameter_sets,
            [0, 0, 0, 1, 0x67, 0x4d, 0x40, 0x29, 0, 0, 0, 1, 0x68, 0xee]
        );
        // The same sets work on the frames this module hands out.
        let mut frame = layout.parameter_sets.clone();
        frame.extend_from_slice(&[0, 0, 0, 1, 0x65, 1]);
        assert_eq!(h264::codec_string(&frame).as_deref(), Some("avc1.4d4029"));
        assert!(h264::is_keyframe(&frame));
    }

    #[test]
    fn annex_b_headers_are_kept_and_damaged_ones_refused() {
        let annex_b = [0, 0, 0, 1, 0x67, 1, 0, 0, 0, 1, 0x68, 2];
        let layout = read_layout(&annex_b, false).unwrap();
        assert_eq!(layout.length_size, None);
        assert_eq!(layout.parameter_sets, annex_b);
        assert!(read_layout(&[1, 0x4d, 0x40, 0x29, 0xff, 0xe1, 0, 9, 0x67], false).is_err());
        assert!(read_layout(&[], false).is_err());
    }

    #[test]
    fn a_stored_sample_becomes_a_frame_with_the_headers_in_front_of_a_keyframe() {
        let layout = Layout {
            length_size: Some(4),
            parameter_sets: vec![0, 0, 0, 1, 0x67, 1, 0, 0, 0, 1, 0x68, 2],
            h265: false,
        };
        let mut out = Vec::new();
        let keyframe = [0, 0, 0, 2, 0x65, 9];
        assert_eq!(layout.frame(&keyframe, &mut out), Some(true));
        assert_eq!(
            out,
            [0, 0, 0, 1, 0x67, 1, 0, 0, 0, 1, 0x68, 2, 0, 0, 0, 1, 0x65, 9]
        );
        // A keyframe that carries its own headers is left as it is.
        let own = [
            0, 0, 0, 2, 0x67, 1, 0, 0, 0, 2, 0x68, 2, 0, 0, 0, 2, 0x65, 9,
        ];
        assert_eq!(layout.frame(&own, &mut out), Some(true));
        assert_eq!(
            out,
            [0, 0, 0, 1, 0x67, 1, 0, 0, 0, 1, 0x68, 2, 0, 0, 0, 1, 0x65, 9]
        );
        assert_eq!(layout.frame(&[0, 0, 0, 2, 0x41, 9], &mut out), Some(false));
        assert_eq!(out, [0, 0, 0, 1, 0x41, 9]);
        assert_eq!(layout.frame(&[0, 0, 0, 9, 0x41], &mut out), None);
    }

    #[test]
    fn parameter_sets_come_out_of_an_hvcc_record() {
        let mut hvcc = vec![1u8; 21];
        hvcc.extend_from_slice(&[0xff, 3]); // length size 4, three arrays
        for (kind, unit) in [(32u8, [0x40u8, 1]), (33, [0x42, 1]), (34, [0x44, 1])] {
            hvcc.extend_from_slice(&[kind, 0, 1, 0, 2]);
            hvcc.extend_from_slice(&unit);
        }
        let layout = read_layout(&hvcc, true).unwrap();
        assert_eq!(layout.length_size, Some(4));
        assert_eq!(layout.format(), "h265");
        assert!(h265::parameter_sets(&layout.parameter_sets).is_some());
        // A keyframe stored without its parameter sets gets them in front.
        let mut frame = Vec::new();
        assert_eq!(
            layout.frame(&[0, 0, 0, 3, 19 << 1, 1, 9], &mut frame),
            Some(true)
        );
        assert!(frame.starts_with(&layout.parameter_sets));
        assert!(read_layout(&hvcc[..30], true).is_err());
    }
}
