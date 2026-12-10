//! Throwaway: decode a camera MCAP's H.264 with FFmpeg, in software and through the
//! operating system's hardware decoder, and time both. Usage: ffdecode IN.mcap OUT_DIR

use anyhow::{bail, Context, Result};
use enumset::enum_set;
use ffmpeg_next as ff;
use ffmpeg_next::ffi;
use foxglove_protos::foxglove::CompressedVideo::CompressedVideo;
use mcap::read::{MessageStream, Options};
use protobuf::Message as _;
use std::fs::File;
use std::io::BufWriter;
use std::path::Path;
use std::time::Instant;

fn read_frames(path: &Path) -> Result<Vec<Vec<u8>>> {
    let file = File::open(path)?;
    let map = unsafe { memmap2::Mmap::map(&file) }?;
    let mut frames = Vec::new();
    for message in MessageStream::new_with_options(&map, enum_set!(Options::IgnoreEndMagic))? {
        let Ok(message) = message else { break };
        let is_video = message
            .channel
            .schema
            .as_ref()
            .is_some_and(|s| s.name == "foxglove.CompressedVideo");
        if is_video {
            let video = CompressedVideo::parse_from_bytes(&message.data)?;
            if !video.data.is_empty() {
                frames.push(video.data);
            }
        }
    }
    Ok(frames)
}

fn has_idr(data: &[u8]) -> bool {
    data.windows(4).any(|w| w[0] == 0 && w[1] == 0 && w[2] == 1 && (w[3] & 0x1f) == 5)
}

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Software { threads: usize },
    Hardware { copy_back: bool },
}

struct Outcome {
    frames: usize,
    hw_frames: usize,
    secs: f64,
    size: (u32, u32),
    cpu_format: String,
}

fn hardware_type() -> ffi::AVHWDeviceType {
    if cfg!(target_os = "macos") {
        ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_VIDEOTOOLBOX
    } else if cfg!(target_os = "windows") {
        ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_D3D11VA
    } else {
        ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI
    }
}

fn decode(frames: &[Vec<u8>], mode: Mode, png: Option<&Path>) -> Result<Outcome> {
    let codec = ff::decoder::find(ff::codec::Id::H264).context("no H.264 decoder")?;
    let mut ctx = ff::codec::context::Context::new_with_codec(codec);
    match mode {
        Mode::Software { threads } => ctx.set_threading(ff::threading::Config {
            kind: ff::threading::Type::Frame,
            count: threads,
        }),
        Mode::Hardware { .. } => unsafe {
            let mut device: *mut ffi::AVBufferRef = std::ptr::null_mut();
            let rc = ffi::av_hwdevice_ctx_create(
                &mut device,
                hardware_type(),
                std::ptr::null(),
                std::ptr::null_mut(),
                0,
            );
            if rc < 0 {
                bail!("no hardware decoder device on this machine (error {rc})");
            }
            (*ctx.as_mut_ptr()).hw_device_ctx = device;
        },
    }
    let mut decoder = ctx.decoder().video()?;

    let mut out = Outcome { frames: 0, hw_frames: 0, secs: 0.0, size: (0, 0), cpu_format: String::new() };
    let mut frame = ff::frame::Video::empty();
    let mut cpu = ff::frame::Video::empty();
    let start = Instant::now();

    let mut take = |decoder: &mut ff::decoder::Video, out: &mut Outcome| -> Result<()> {
        while decoder.receive_frame(&mut frame).is_ok() {
            out.frames += 1;
            out.size = (frame.width(), frame.height());
            let on_gpu = frame.format() != ff::format::Pixel::YUV420P
                && frame.format() != ff::format::Pixel::YUVJ420P;
            if on_gpu {
                out.hw_frames += 1;
            }
            let want_copy = matches!(mode, Mode::Hardware { copy_back: true });
            let want_png = png.is_some() && out.frames == 30;
            if on_gpu && (want_copy || want_png) {
                let rc = unsafe { ffi::av_hwframe_transfer_data(cpu.as_mut_ptr(), frame.as_ptr(), 0) };
                if rc < 0 {
                    bail!("copy from the hardware decoder failed (error {rc})");
                }
                out.cpu_format = format!("{:?}", cpu.format());
            }
            if want_png {
                let src = if on_gpu { &cpu } else { &frame };
                let (w, h) = (src.width(), src.height());
                let mut scaler = ff::software::scaling::Context::get(
                    src.format(), w, h, ff::format::Pixel::RGB24, w, h,
                    ff::software::scaling::Flags::BILINEAR,
                )?;
                let mut rgb = ff::frame::Video::empty();
                scaler.run(src, &mut rgb)?;
                let stride = rgb.stride(0);
                let mut pixels = Vec::with_capacity((w * h * 3) as usize);
                for row in 0..h as usize {
                    pixels.extend_from_slice(&rgb.data(0)[row * stride..row * stride + w as usize * 3]);
                }
                let mut enc = png::Encoder::new(BufWriter::new(File::create(png.unwrap())?), w, h);
                enc.set_color(png::ColorType::Rgb);
                enc.set_depth(png::BitDepth::Eight);
                enc.write_header()?.write_image_data(&pixels)?;
            }
        }
        Ok(())
    };

    for (i, data) in frames.iter().enumerate() {
        let mut packet = ff::Packet::copy(data);
        packet.set_pts(Some(i as i64));
        packet.set_dts(Some(i as i64));
        decoder.send_packet(&packet)?;
        take(&mut decoder, &mut out)?;
    }
    decoder.send_eof()?;
    take(&mut decoder, &mut out)?;
    out.secs = start.elapsed().as_secs_f64();
    Ok(out)
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();
    if args.len() != 3 {
        bail!("usage: ffdecode IN.mcap OUT_DIR");
    }
    ff::init()?;
    unsafe { ffi::av_log_set_level(ffi::AV_LOG_ERROR) };
    let out_dir = Path::new(&args[2]);
    std::fs::create_dir_all(out_dir)?;
    let all = read_frames(Path::new(&args[1]))?;
    let first = all.iter().position(|f| has_idr(f)).context("no keyframe")?;
    let frames = &all[first..];
    let footage_secs = frames.len() as f64 / 20.0;
    println!("{} frames from the first keyframe (~{footage_secs:.0}s of footage at 20 fps)", frames.len());

    let runs = [
        ("software, 1 thread", Mode::Software { threads: 1 }, None),
        ("software, all cores", Mode::Software { threads: 0 }, None),
        ("hardware, pictures stay on the GPU", Mode::Hardware { copy_back: false }, Some("hw.png")),
        ("hardware, pictures copied to memory", Mode::Hardware { copy_back: true }, None),
    ];
    for (label, mode, png) in runs {
        let png_path = png.map(|p| out_dir.join(p));
        match decode(frames, mode, png_path.as_deref()) {
            Ok(o) => println!(
                "{label:38} {} frames {}x{} in {:.2}s = {:.0} fps ({:.1}x real time), from hardware decoder: {}{}",
                o.frames, o.size.0, o.size.1, o.secs, o.frames as f64 / o.secs,
                footage_secs / o.secs, o.hw_frames,
                if o.cpu_format.is_empty() { String::new() } else { format!(", copied as {}", o.cpu_format) }
            ),
            Err(e) => println!("{label:38} FAILED: {e}"),
        }
    }
    Ok(())
}
