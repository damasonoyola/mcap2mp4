//! How close a re-encoded picture is to the camera's own: SSIM, computed the way FFmpeg's
//! `ssim` filter and x264 compute it, so the numbers can be checked against theirs.
//!
//! Each plane is cut into 4x4 blocks; SSIM is taken over every 8x8 window made of 2x2
//! blocks (windows overlap by half) and averaged. A picture's value is the planes' values
//! weighted by their number of pixels, which is FFmpeg's "All".

use anyhow::{bail, Context, Result};
use ffmpeg_next as ff;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

/// Sums over one 4x4 block of two planes: of a, of b, of a² + b², of a·b.
#[derive(Clone, Copy, Default)]
struct Sums {
    a: u32,
    b: u32,
    squares: u32,
    product: u32,
}

impl std::ops::Add for Sums {
    type Output = Sums;
    fn add(self, o: Sums) -> Sums {
        Sums {
            a: self.a + o.a,
            b: self.b + o.b,
            squares: self.squares + o.squares,
            product: self.product + o.product,
        }
    }
}

/// SSIM of one 8x8 window from its sums (x264's `ssim_end1`).
fn window(s: Sums) -> f64 {
    const C1: f64 = 0.01 * 0.01 * 255.0 * 255.0 * 64.0;
    const C2: f64 = 0.03 * 0.03 * 255.0 * 255.0 * 64.0 * 63.0;
    let (a, b) = (f64::from(s.a), f64::from(s.b));
    let variance = f64::from(s.squares) * 64.0 - a * a - b * b;
    let covariance = f64::from(s.product) * 64.0 - a * b;
    (2.0 * a * b + C1) * (2.0 * covariance + C2) / ((a * a + b * b + C1) * (variance + C2))
}

/// Mean SSIM of two planes of the same size, and how many windows that is.
pub fn plane(
    a: &[u8],
    a_stride: usize,
    b: &[u8],
    b_stride: usize,
    width: usize,
    height: usize,
) -> (f64, usize) {
    let (columns, rows) = (width / 4, height / 4);
    if columns < 2 || rows < 2 {
        return (1.0, 0);
    }
    let block = |x: usize, y: usize| {
        let mut s = Sums::default();
        for row in 0..4 {
            let (pa, pb) = (
                (y * 4 + row) * a_stride + x * 4,
                (y * 4 + row) * b_stride + x * 4,
            );
            for (&p, &q) in a[pa..pa + 4].iter().zip(&b[pb..pb + 4]) {
                let (p, q) = (u32::from(p), u32::from(q));
                s.a += p;
                s.b += q;
                s.squares += p * p + q * q;
                s.product += p * q;
            }
        }
        s
    };
    // Two rows of block sums at a time, so the memory used is one row of the picture.
    let mut above: Vec<Sums> = (0..columns).map(|x| block(x, 0)).collect();
    let mut total = 0.0;
    for y in 1..rows {
        let below: Vec<Sums> = (0..columns).map(|x| block(x, y)).collect();
        for x in 0..columns - 1 {
            total += window(above[x] + above[x + 1] + below[x] + below[x + 1]);
        }
        above = below;
    }
    let windows = (columns - 1) * (rows - 1);
    (total / windows as f64, windows)
}

/// SSIM of two decoded pictures (FFmpeg's "All"), or None when they cannot be compared:
/// different sizes or a layout other than 8-bit planes.
pub fn picture(a: &ff::frame::Video, b: &ff::frame::Video) -> Option<f64> {
    if (a.width(), a.height()) != (b.width(), b.height()) || a.planes() != b.planes() {
        return None;
    }
    let mut weighted = 0.0;
    let mut pixels = 0.0;
    for index in 0..a.planes() {
        let (width, height) = (
            a.plane_width(index) as usize,
            a.plane_height(index) as usize,
        );
        if (width, height)
            != (
                b.plane_width(index) as usize,
                b.plane_height(index) as usize,
            )
        {
            return None;
        }
        let (value, _) = plane(
            a.data(index),
            a.stride(index),
            b.data(index),
            b.stride(index),
            width,
            height,
        );
        let count = (width * height) as f64;
        weighted += value * count;
        pixels += count;
    }
    (pixels > 0.0).then(|| weighted / pixels)
}

/// The pictures of the first video in a file, decoded one at a time in showing order.
struct Pictures {
    input: ff::format::context::Input,
    index: usize,
    decoder: ff::decoder::Video,
    flushed: bool,
}

impl Pictures {
    fn open(path: &Path) -> Result<Self> {
        let input =
            ff::format::input(path).with_context(|| format!("cannot open {}", path.display()))?;
        let stream = input
            .streams()
            .best(ff::media::Type::Video)
            .with_context(|| format!("{} has no video", path.display()))?;
        let index = stream.index();
        let mut context = ff::codec::context::Context::from_parameters(stream.parameters())?;
        context.set_threading(ff::codec::threading::Config {
            kind: ff::codec::threading::Type::Frame,
            count: 0,
        });
        let decoder = context.decoder().video()?;
        Ok(Pictures {
            input,
            index,
            decoder,
            flushed: false,
        })
    }

    /// The next picture into `picture`; false at the end.
    fn next(&mut self, picture: &mut ff::frame::Video) -> Result<bool> {
        loop {
            if self.decoder.receive_frame(picture).is_ok() {
                return Ok(true);
            }
            if self.flushed {
                return Ok(false);
            }
            let mut packet = ff::Packet::empty();
            match packet.read(&mut self.input) {
                Ok(()) if packet.stream() == self.index => {
                    // A frame that cannot be decoded is skipped; a picture lost on one side
                    // shows up as a count that does not match.
                    let _ = self.decoder.send_packet(&packet);
                }
                Ok(()) => {}
                Err(ff::Error::Eof) => {
                    self.decoder.send_eof()?;
                    self.flushed = true;
                }
                Err(e) => return Err(e.into()),
            }
        }
    }
}

/// Mean SSIM of two videos of the same frames, picture by picture in showing order, and
/// how many pictures were compared. Both are decoded side by side, so only a picture of
/// each is held at a time. Setting `cancel` stops it with an error.
pub fn compare_videos(
    reference: &Path,
    other: &Path,
    cancel: Option<&AtomicBool>,
) -> Result<(f64, usize)> {
    let (mut a, mut b) = (Pictures::open(reference)?, Pictures::open(other)?);
    let (mut first, mut second) = (ff::frame::Video::empty(), ff::frame::Video::empty());
    let mut total = 0.0;
    let mut count = 0;
    loop {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            bail!("stopped");
        }
        match (a.next(&mut first)?, b.next(&mut second)?) {
            (true, true) => {
                total +=
                    picture(&first, &second).context("the pictures differ in size or layout")?;
                count += 1;
            }
            (false, false) => break,
            _ => bail!(
                "{} and {} do not have the same number of pictures",
                reference.display(),
                other.display()
            ),
        }
    }
    if count == 0 {
        bail!("{} has no pictures", reference.display());
    }
    Ok((total / count as f64, count))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn noise(len: usize, seed: u32) -> Vec<u8> {
        let mut state = seed;
        (0..len)
            .map(|_| {
                state = state.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                (state >> 16) as u8
            })
            .collect()
    }

    #[test]
    fn a_plane_matches_itself_exactly() {
        let a = noise(64 * 48, 1);
        let (value, windows) = plane(&a, 64, &a, 64, 64, 48);
        assert!((value - 1.0).abs() < 1e-12);
        assert_eq!(windows, 15 * 11);
    }

    #[test]
    fn more_change_scores_lower() {
        let a = noise(64 * 48, 1);
        let small: Vec<u8> = a.iter().map(|&p| p.saturating_add(2)).collect();
        let unrelated = noise(64 * 48, 7);
        let (near, _) = plane(&a, 64, &small, 64, 64, 48);
        let (far, _) = plane(&a, 64, &unrelated, 64, 64, 48);
        assert!(near > 0.99 && near < 1.0, "{near}");
        assert!(far < 0.1, "{far}");
    }

    #[test]
    fn strides_wider_than_the_picture_are_followed() {
        let a = noise(64 * 48, 3);
        let mut padded = vec![0u8; 80 * 48];
        for row in 0..48 {
            padded[row * 80..row * 80 + 64].copy_from_slice(&a[row * 64..row * 64 + 64]);
        }
        let (value, _) = plane(&a, 64, &padded, 80, 64, 48);
        assert!((value - 1.0).abs() < 1e-12);
    }

    #[test]
    fn a_window_of_one_flat_grey_is_one() {
        let flat = Sums {
            a: 64 * 100,
            b: 64 * 100,
            squares: 64 * 2 * 100 * 100,
            product: 64 * 100 * 100,
        };
        assert!((window(flat) - 1.0).abs() < 1e-12);
    }
}
