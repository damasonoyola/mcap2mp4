//! The little H.264 knowledge the converter needs: where the units of a frame are,
//! which frames are keyframes, and where the stream's parameter sets are.
//!
//! Frames arrive in "Annex-B" form: units separated by the bytes 00 00 01.

const NAL_IDR: u8 = 5;
const NAL_SPS: u8 = 7;
const NAL_PPS: u8 = 8;

/// Iterates over the units of one Annex-B frame, without their start codes.
pub struct NalUnits<'a> {
    data: &'a [u8],
    next: Option<usize>,
}

pub fn nal_units(data: &[u8]) -> NalUnits<'_> {
    NalUnits {
        data,
        next: find_start_code(data, 0).map(|i| i + 3),
    }
}

fn find_start_code(data: &[u8], from: usize) -> Option<usize> {
    data.get(from..)?
        .windows(3)
        .position(|w| w == [0, 0, 1])
        .map(|i| from + i)
}

impl<'a> Iterator for NalUnits<'a> {
    type Item = &'a [u8];

    fn next(&mut self) -> Option<&'a [u8]> {
        loop {
            let start = self.next?;
            let end = match find_start_code(self.data, start) {
                Some(i) => {
                    self.next = Some(i + 3);
                    i
                }
                None => {
                    self.next = None;
                    self.data.len()
                }
            };
            // A four-byte start code (00 00 00 01) leaves its first zero on the unit before it.
            let mut unit = &self.data[start..end];
            while let [rest @ .., 0] = unit {
                unit = rest;
            }
            if !unit.is_empty() {
                return Some(unit);
            }
        }
    }
}

fn nal_type(unit: &[u8]) -> u8 {
    unit[0] & 0x1f
}

/// The first byte of each unit of a frame, in order. Unlike [`nal_units`] this does not
/// look for where a unit ends, so a caller that stops at the picture (by far the largest
/// unit, and the last) never reads it. Indexing a long recording asks about every frame;
/// reading them all through took as long as copying them.
pub(crate) fn unit_headers(data: &[u8]) -> impl Iterator<Item = u8> + '_ {
    let mut from = 0;
    std::iter::from_fn(move || loop {
        let start = find_start_code(data, from)? + 3;
        from = start;
        if let Some(&header) = data.get(start) {
            return Some(header);
        }
    })
}

/// The type of the frame's first picture slice (unit types 1 to 5): it says what kind of
/// frame this is, and every slice of a keyframe has the keyframe's type.
fn first_slice_type(frame: &[u8]) -> Option<u8> {
    unit_headers(frame)
        .map(|header| header & 0x1f)
        .find(|kind| (1..=NAL_IDR).contains(kind))
}

/// A keyframe can be decoded without any frame before it.
pub fn is_keyframe(frame: &[u8]) -> bool {
    first_slice_type(frame) == Some(NAL_IDR)
}

/// The stream's parameter sets (SPS and PPS) from this frame, in Annex-B form, if it
/// carries both. The MP4 header is built from them.
pub fn parameter_sets(frame: &[u8]) -> Option<Vec<u8>> {
    let sps = nal_units(frame).find(|u| nal_type(u) == NAL_SPS)?;
    let pps = nal_units(frame).find(|u| nal_type(u) == NAL_PPS)?;
    let mut out = Vec::with_capacity(sps.len() + pps.len() + 8);
    for unit in [sps, pps] {
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(unit);
    }
    Some(out)
}

/// The codec description players and decoders ask for, `avc1.PPCCLL`: the profile,
/// compatibility flags and level from this frame's SPS, in hexadecimal.
pub fn codec_string(frame: &[u8]) -> Option<String> {
    let sps = nal_units(frame).find(|u| nal_type(u) == NAL_SPS)?;
    nal_units(frame).find(|u| nal_type(u) == NAL_PPS)?;
    let [_, profile, compatibility, level, ..] = sps else {
        return None;
    };
    Some(format!("avc1.{profile:02x}{compatibility:02x}{level:02x}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_units_on_three_and_four_byte_start_codes() {
        let frame = [
            0, 0, 0, 1, 0x67, 0xaa, 0, 0, 1, 0x68, 0xbb, 0, 0, 0, 1, 0x65, 0xcc, 0xdd,
        ];
        let units: Vec<&[u8]> = nal_units(&frame).collect();
        assert_eq!(
            units,
            vec![
                &[0x67, 0xaa][..],
                &[0x68, 0xbb][..],
                &[0x65, 0xcc, 0xdd][..]
            ]
        );
    }

    #[test]
    fn no_start_code_means_no_units() {
        assert_eq!(nal_units(&[1, 2, 3, 4]).count(), 0);
        assert_eq!(nal_units(&[]).count(), 0);
    }

    #[test]
    fn keyframe_is_a_frame_with_an_idr_unit() {
        assert!(is_keyframe(&[0, 0, 1, 0x06, 1, 0, 0, 1, 0x65, 9]));
        assert!(!is_keyframe(&[0, 0, 1, 0x06, 1, 0, 0, 1, 0x41, 9]));
    }

    #[test]
    fn the_first_slice_decides_and_the_rest_of_the_frame_is_not_read() {
        // A frame is one picture: what follows its first slice is that slice's data, or
        // more slices of the same kind. Bytes there that look like a keyframe unit do not
        // make a keyframe of it.
        assert!(!is_keyframe(&[0, 0, 1, 0x41, 9, 0, 0, 1, 0x65, 9]));
        // A start code with nothing after it has no header to read.
        assert!(!is_keyframe(&[0, 0, 1, 0x06, 1, 0, 0, 1]));
        assert_eq!(
            unit_headers(&[0, 0, 0, 1, 0x67, 0xaa, 0, 0, 1, 0x68, 0, 0, 1, 0x65, 7])
                .collect::<Vec<_>>(),
            [0x67, 0x68, 0x65]
        );
    }

    #[test]
    fn codec_string_comes_from_the_sps() {
        let frame = [
            0, 0, 1, 0x67, 0x4d, 0x40, 0x29, 9, 0, 0, 1, 0x68, 3, 0, 0, 1, 0x65, 4,
        ];
        assert_eq!(codec_string(&frame).as_deref(), Some("avc1.4d4029"));
        assert_eq!(codec_string(&[0, 0, 1, 0x65, 4]), None);
    }

    #[test]
    fn parameter_sets_need_both_sps_and_pps() {
        let both = [0, 0, 1, 0x67, 1, 2, 0, 0, 1, 0x68, 3, 0, 0, 1, 0x65, 4];
        assert_eq!(
            parameter_sets(&both).unwrap(),
            vec![0, 0, 0, 1, 0x67, 1, 2, 0, 0, 0, 1, 0x68, 3]
        );
        assert!(parameter_sets(&[0, 0, 1, 0x67, 1, 2, 0, 0, 1, 0x65, 4]).is_none());
    }
}
