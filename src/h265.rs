//! The little H.265 knowledge the viewer needs to play a re-encoded video: which frames
//! are keyframes, where the stream's parameter sets are, and what to call the stream.
//!
//! Frames are in Annex-B form, as in `h264`; only the unit header differs.

use crate::h264::{nal_units, unit_headers};

const NAL_VPS: u8 = 32;
const NAL_SPS: u8 = 33;
const NAL_PPS: u8 = 34;

fn nal_type(unit: &[u8]) -> u8 {
    (unit[0] >> 1) & 0x3f
}

/// The type of the frame's first picture slice (unit types 0 to 31), found without reading
/// the slice (see `h264::unit_headers`).
fn first_slice_type(frame: &[u8]) -> Option<u8> {
    unit_headers(frame)
        .map(|header| (header >> 1) & 0x3f)
        .find(|kind| *kind < NAL_VPS)
}

/// A keyframe can be decoded without any frame before it (unit types 16 to 23).
pub fn is_keyframe(frame: &[u8]) -> bool {
    first_slice_type(frame).is_some_and(|kind| (16..=23).contains(&kind))
}

/// A leading picture of a CRA keyframe that refers to pictures before that keyframe (RASL,
/// unit types 8 and 9). It cannot be decoded when decoding starts at that keyframe.
pub fn needs_pictures_before_keyframe(frame: &[u8]) -> bool {
    matches!(first_slice_type(frame), Some(8 | 9))
}

/// The stream's parameter sets (VPS, SPS and PPS) from this frame, in Annex-B form, if it
/// carries all three.
pub fn parameter_sets(frame: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    for wanted in [NAL_VPS, NAL_SPS, NAL_PPS] {
        let unit = nal_units(frame).find(|u| nal_type(u) == wanted)?;
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(unit);
    }
    Some(out)
}

/// The codec description decoders ask for, such as `hvc1.1.6.L120.90`, from this frame's
/// SPS: profile, compatibility flags, tier and level, then the constraint bytes.
pub fn codec_string(frame: &[u8]) -> Option<String> {
    parameter_sets(frame)?;
    let sps = nal_units(frame).find(|u| nal_type(u) == NAL_SPS)?;
    // Inside a unit, 00 00 03 stands for 00 00: the 03 is there only so the bytes cannot
    // look like a start code. The fields read here come after the two header bytes and one
    // byte of ids.
    let mut plain = Vec::with_capacity(15);
    let mut zeros = 0;
    for &byte in sps.iter().take(24) {
        if zeros >= 2 && byte == 3 {
            zeros = 0;
            continue;
        }
        zeros = if byte == 0 { zeros + 1 } else { 0 };
        plain.push(byte);
    }
    let [_, _, _, general, c0, c1, c2, c3, constraints @ .., level] = plain.get(..15)? else {
        return None;
    };
    let space = ["", "A", "B", "C"][usize::from(general >> 6)];
    let tier = if general & 0x20 != 0 { 'H' } else { 'L' };
    let profile = general & 0x1f;
    // The compatibility flags are written with their bits in reverse order.
    let compatibility = u32::from_be_bytes([*c0, *c1, *c2, *c3]).reverse_bits();
    let mut text = format!("hvc1.{space}{profile}.{compatibility:x}.{tier}{level}");
    let used = constraints
        .iter()
        .rposition(|&b| b != 0)
        .map_or(0, |i| i + 1);
    for byte in &constraints[..used] {
        text.push_str(&format!(".{byte:x}"));
    }
    Some(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    const VPS: [u8; 4] = [0, 0, 1, 0x40];
    const PPS: [u8; 5] = [0, 0, 1, 0x44, 1];

    fn frame_with(sps: &[u8], picture: u8) -> Vec<u8> {
        let mut frame = VPS.to_vec();
        frame.extend_from_slice(&[1, 0x0c]);
        frame.extend_from_slice(&[0, 0, 1]);
        frame.extend_from_slice(sps);
        frame.extend_from_slice(&PPS);
        frame.extend_from_slice(&[0, 0, 1, picture, 1, 9]);
        frame
    }

    // Main profile, main tier, level 4 (120), as x265 writes it.
    const SPS: [u8; 16] = [
        0x42, 0x01, 0x01, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00, 0x03, 0x00, 0x00,
        0x03,
    ];

    #[test]
    fn keyframes_are_the_random_access_pictures() {
        // Type 19 (IDR) and type 1 (an ordinary picture); the type is in bits 1 to 6.
        assert!(is_keyframe(&frame_with(&SPS, 19 << 1)));
        assert!(!is_keyframe(&[0, 0, 1, 1 << 1, 1, 9]));
    }

    #[test]
    fn the_first_slice_says_what_the_frame_is() {
        // An ordinary picture whose data holds bytes that look like an IDR unit is not a
        // keyframe, and a RASL picture (type 9) is known by its first slice alone.
        assert!(!is_keyframe(&[0, 0, 1, 1 << 1, 1, 9, 0, 0, 1, 19 << 1, 1]));
        assert!(needs_pictures_before_keyframe(&[0, 0, 1, 9 << 1, 1, 9]));
        assert!(!needs_pictures_before_keyframe(&[
            0,
            0,
            1,
            1 << 1,
            1,
            0,
            0,
            1,
            9 << 1,
            1
        ]));
    }

    #[test]
    fn rasl_pictures_need_what_came_before_the_keyframe() {
        assert!(needs_pictures_before_keyframe(&[0, 0, 1, 8 << 1, 1, 9]));
        assert!(needs_pictures_before_keyframe(&[0, 0, 1, 9 << 1, 1, 9]));
        // RADL (type 6) and ordinary pictures (type 1) decode from the keyframe on.
        assert!(!needs_pictures_before_keyframe(&[0, 0, 1, 6 << 1, 1, 9]));
        assert!(!needs_pictures_before_keyframe(&[0, 0, 1, 1 << 1, 1, 9]));
    }

    #[test]
    fn parameter_sets_need_all_three() {
        let frame = frame_with(&SPS, 19 << 1);
        let sets = parameter_sets(&frame).unwrap();
        assert_eq!(nal_units(&sets).count(), 3);
        assert!(parameter_sets(&frame[6..]).is_none());
    }

    #[test]
    fn codec_string_comes_from_the_sps() {
        let mut sps = SPS.to_vec();
        sps.extend_from_slice(&[0x00, 0x78, 0xa0]);
        let frame = frame_with(&sps, 19 << 1);
        assert_eq!(codec_string(&frame).as_deref(), Some("hvc1.1.6.L120.90"));
        assert_eq!(codec_string(&[0, 0, 1, 19 << 1, 1]), None);
    }
}
