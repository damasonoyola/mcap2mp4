//! What re-encoding a video means: the format, and the settings that turn into for the
//! encoder. Copying the video as recorded (no `Reencode`) stays the default.

/// The video format written when re-encoding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Codec {
    H264,
    H265,
}

/// Settings for one re-encode.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Reencode {
    pub codec: Codec,
    /// The encoder's constant-quality number (CRF): lower is better and larger. With a
    /// `target`, used only when the quality cannot be measured.
    pub crf: u8,
    /// Pick the CRF for each video: the highest that keeps the picture at this SSIM against
    /// the camera's own, tried on the video's first frames. None uses `crf` as it is.
    pub target: Option<f64>,
    /// The encoder's speed preset ("medium", "slow", ...): slower gives smaller files.
    pub effort: &'static str,
    /// Shrink the picture to at most this height, keeping its shape. None keeps the size.
    pub max_height: Option<u32>,
    /// Keep the video as recorded when re-encoding does not make it smaller. Off only for
    /// checking the encoder itself.
    pub keep_if_smaller: bool,
}

/// The speed presets x264 and x265 both know, fastest (largest file) first.
pub const EFFORTS: [&str; 10] = [
    "ultrafast",
    "superfast",
    "veryfast",
    "faster",
    "fast",
    "medium",
    "slow",
    "slower",
    "veryslow",
    "placebo",
];

/// SSIM a re-encode must keep against the camera's own picture to count as the same
/// quality. A common convention for "looks the same", not a guarantee.
pub const SAME_QUALITY_SSIM: f64 = 0.98;

/// Settings that keep the picture the same to the eye while dropping what the camera spent
/// beyond that. The CRF is found per video: on sample footage SSIM 0.98 took CRF 14 for a
/// 640x512 thermal camera (about a third of the size) and CRF 28 for 1080p daylight video
/// (about half), while grainy night video could not reach it below its recorded size and
/// was kept as recorded. The CRF here is for when quality cannot be measured.
pub fn same_quality(codec: Codec) -> Reencode {
    Reencode {
        codec,
        crf: match codec {
            Codec::H264 => 16,
            Codec::H265 => 14,
        },
        target: Some(SAME_QUALITY_SSIM),
        effort: "medium",
        max_height: None,
        keep_if_smaller: true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_quality_is_the_measured_setting_for_each_format() {
        assert_eq!(same_quality(Codec::H265).crf, 14);
        assert_eq!(same_quality(Codec::H264).crf, 16);
        assert!(EFFORTS.contains(&same_quality(Codec::H265).effort));
    }
}
