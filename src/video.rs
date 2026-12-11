//! The two video formats a camera may record, H.264 and H.265, and what differs between
//! them for copying and playing: how keyframes and parameter sets look, and which decoder
//! reads them. Frames are Annex-B in both.

use crate::{h264, h265};
use ffmpeg_next as ff;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    H264,
    H265,
}

impl Format {
    /// The format named in a recording's video message (`foxglove.CompressedVideo`'s
    /// `format`), in any case. None for a format that cannot be copied or played.
    pub fn from_name(name: &str) -> Option<Self> {
        match name.to_ascii_lowercase().as_str() {
            "h264" | "avc" => Some(Format::H264),
            "h265" | "hevc" => Some(Format::H265),
            _ => None,
        }
    }

    /// The name shown to people.
    pub fn label(self) -> &'static str {
        match self {
            Format::H264 => "H.264",
            Format::H265 => "H.265",
        }
    }

    pub fn is_keyframe(self, frame: &[u8]) -> bool {
        match self {
            Format::H264 => h264::is_keyframe(frame),
            Format::H265 => h265::is_keyframe(frame),
        }
    }

    /// A frame that cannot be decoded when decoding starts at the keyframe before it: an
    /// H.265 RASL picture. H.264 has none.
    pub fn needs_pictures_before_keyframe(self, frame: &[u8]) -> bool {
        match self {
            Format::H264 => false,
            Format::H265 => h265::needs_pictures_before_keyframe(frame),
        }
    }

    /// The stream's parameter sets from this frame, in Annex-B form, if it carries them all.
    pub fn parameter_sets(self, frame: &[u8]) -> Option<Vec<u8>> {
        match self {
            Format::H264 => h264::parameter_sets(frame),
            Format::H265 => h265::parameter_sets(frame),
        }
    }

    /// What a decoder calls a stream that starts with this frame.
    pub fn codec_string(self, frame: &[u8]) -> Option<String> {
        match self {
            Format::H264 => h264::codec_string(frame),
            Format::H265 => h265::codec_string(frame),
        }
    }

    pub fn codec_id(self) -> ff::codec::Id {
        match self {
            Format::H264 => ff::codec::Id::H264,
            Format::H265 => ff::codec::Id::HEVC,
        }
    }

    /// The MP4 sample entry. Apple's players open H.265 in MP4 only when tagged `hvc1`.
    pub fn tag(self) -> [u8; 4] {
        match self {
            Format::H264 => *b"avc1",
            Format::H265 => *b"hvc1",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_read_in_any_case() {
        assert_eq!(Format::from_name("H264"), Some(Format::H264));
        assert_eq!(Format::from_name("hevc"), Some(Format::H265));
        assert_eq!(Format::from_name("h265"), Some(Format::H265));
        assert_eq!(Format::from_name("vp9"), None);
        assert_eq!(Format::from_name(""), None);
    }

    #[test]
    fn keyframes_follow_each_formats_own_rules() {
        // An H.264 IDR unit (type 5) and an H.265 IDR unit (type 19).
        let avc = [0, 0, 1, 0x65, 1];
        let hevc = [0, 0, 1, 19 << 1, 1, 9];
        assert!(Format::H264.is_keyframe(&avc));
        assert!(!Format::H265.is_keyframe(&avc));
        assert!(Format::H265.is_keyframe(&hevc));
    }
}
