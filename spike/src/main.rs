//! Throwaway feasibility check: can we read a camera MCAP, write an MP4 and decode
//! frames without ffmpeg? Usage: spike IN.mcap OUT_DIR

use anyhow::{bail, Context, Result};
use enumset::enum_set;
use foxglove_protos::foxglove::CompressedVideo::CompressedVideo;
use mcap::read::{MessageStream, Options};
use openh264::formats::YUVSource;
use protobuf::Message as _;
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::Path;
use std::time::Instant;

struct Frame {
    log_time: u64,
    data: Vec<u8>,
}

fn read_frames(path: &Path) -> Result<(Vec<Frame>, String, bool)> {
    let file = File::open(path).context("open mcap")?;
    let map = unsafe { memmap2::Mmap::map(&file) }.context("map mcap")?;
    let mut frames = Vec::new();
    let mut format = String::new();
    let mut cut_off = false;
    let stream = MessageStream::new_with_options(&map, enum_set!(Options::IgnoreEndMagic))?;
    for message in stream {
        let message = match message {
            Ok(m) => m,
            Err(e) => {
                eprintln!("  reading stopped: {e}");
                cut_off = true;
                break;
            }
        };
        let is_video = message
            .channel
            .schema
            .as_ref()
            .is_some_and(|s| s.name == "foxglove.CompressedVideo");
        if !is_video {
            continue;
        }
        let video = CompressedVideo::parse_from_bytes(&message.data)?;
        if video.data.is_empty() {
            continue;
        }
        if format.is_empty() {
            format = video.format.to_lowercase();
        }
        frames.push(Frame { log_time: message.log_time, data: video.data });
    }
    Ok((frames, format, cut_off))
}

/// NAL unit types found in one Annex-B access unit.
fn nal_types(data: &[u8]) -> Vec<u8> {
    let mut types = Vec::new();
    let mut i = 0;
    while i + 3 < data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            types.push(data[i + 3] & 0x1f);
            i += 3;
        } else {
            i += 1;
        }
    }
    types
}

fn is_keyframe(data: &[u8]) -> bool {
    nal_types(data).contains(&5)
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();
    if args.len() != 3 {
        bail!("usage: spike IN.mcap OUT_DIR");
    }
    let input = Path::new(&args[1]);
    let out_dir = Path::new(&args[2]);
    std::fs::create_dir_all(out_dir)?;
    let name = input.file_name().unwrap().to_string_lossy().to_string();

    let t = Instant::now();
    let (frames, format, cut_off) = read_frames(input)?;
    println!(
        "{name}: frames={} format={format} cut_off={cut_off} read in {:.2}s",
        frames.len(),
        t.elapsed().as_secs_f64()
    );
    if frames.is_empty() {
        bail!("no video frames");
    }

    // Same listing as tools/reference_dump.py, for a byte-for-byte comparison.
    let mut dump = BufWriter::new(File::create(out_dir.join(format!("{name}.frames.txt")))?);
    for f in &frames {
        let hash = Sha256::digest(&f.data);
        let hex: String = hash.iter().map(|b| format!("{b:02x}")).collect();
        writeln!(dump, "{} {}", f.log_time, hex)?;
    }
    dump.flush()?;

    let first_key = frames.iter().position(|f| is_keyframe(&f.data));
    let keyframes = frames.iter().filter(|f| is_keyframe(&f.data)).count();
    println!("  first keyframe at frame {first_key:?}, keyframes={keyframes}");
    println!("  first frame NAL types: {:?}", nal_types(&frames[0].data));
    let start = first_key.context("no keyframe in file")?;

    // Decode everything once: gives the picture size, a screenshot and a speed number.
    let mut decoder = openh264::decoder::Decoder::new()?;
    let t = Instant::now();
    let (mut decoded, mut errors, mut size) = (0usize, 0usize, (0usize, 0usize));
    let mut shot_done = false;
    for f in &frames[start..] {
        match decoder.decode(&f.data) {
            Ok(Some(yuv)) => {
                decoded += 1;
                size = yuv.dimensions();
                if !shot_done && decoded == 30 {
                    let mut rgb = vec![0u8; size.0 * size.1 * 3];
                    yuv.write_rgb8(&mut rgb);
                    let png_file = BufWriter::new(File::create(out_dir.join(format!("{name}.png")))?);
                    let mut enc = png::Encoder::new(png_file, size.0 as u32, size.1 as u32);
                    enc.set_color(png::ColorType::Rgb);
                    enc.set_depth(png::BitDepth::Eight);
                    enc.write_header()?.write_image_data(&rgb)?;
                    shot_done = true;
                }
            }
            Ok(None) => {}
            Err(_) => errors += 1,
        }
    }
    let secs = t.elapsed().as_secs_f64();
    let span = (frames.last().unwrap().log_time - frames[start].log_time) as f64 / 1e9;
    println!(
        "  decode: {decoded} frames {}x{} errors={errors} in {secs:.2}s = {:.0} fps ({:.1}x real time over {span:.1}s)",
        size.0, size.1, decoded as f64 / secs, span / secs
    );

    // Remux without re-encoding, each frame at its own recorded time.
    let t = Instant::now();
    let out_path = out_dir.join(format!("{name}.mp4"));
    let fps = (frames.len() - start - 1) as f64 / span.max(0.001);
    let mut muxer = muxide::api::MuxerBuilder::new(File::create(&out_path)?)
        .video(muxide::api::VideoCodec::H264, size.0 as u32, size.1 as u32, fps)
        .with_fast_start(true)
        .build()?;
    let t0 = frames[start].log_time;
    for f in &frames[start..] {
        muxer.write_video((f.log_time - t0) as f64 / 1e9, &f.data, is_keyframe(&f.data))?;
    }
    muxer.finish()?;
    println!(
        "  mp4: {} bytes in {:.2}s -> {}",
        std::fs::metadata(&out_path)?.len(),
        t.elapsed().as_secs_f64(),
        out_path.display()
    );
    Ok(())
}
