//! Re-encoding through the whole converter, on H.264 made here with x264, so no recording
//! is needed. Each case converts the same recording twice, copied and re-encoded, and reads
//! both MP4s back with FFmpeg.

use ffmpeg_next as ff;
use foxglove_protos::foxglove::CompressedVideo::CompressedVideo;
use mcap::records::MessageHeader;
use mcap2mp4::convert::{self, Options, Summary};
use mcap2mp4::reencode::{self, Codec, Reencode};
use protobuf::Message as _;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

const S: u64 = 1_000_000_000;
const T0: u64 = 1_700_000_000 * S;
const WIDTH: u32 = 160;
const HEIGHT: u32 = 120;

/// `count` H.264 frames as a camera sends them: Annex-B, no reordering, a keyframe with its
/// parameter sets every `gop` frames. `noise` makes them hard to compress.
fn camera_frames(count: usize, gop: u32, noise: bool) -> Vec<Vec<u8>> {
    camera_frames_with("libx264", count, gop, noise)
}

/// Like a camera that records H.265: no reordered frames, parameter sets on every keyframe.
fn h265_camera_frames(count: usize, gop: u32) -> Vec<Vec<u8>> {
    camera_frames_with("libx265", count, gop, false)
}

fn camera_frames_with(encoder: &str, count: usize, gop: u32, noise: bool) -> Vec<Vec<u8>> {
    mcap2mp4::init().unwrap();
    let codec = ff::encoder::find_by_name(encoder).unwrap();
    let mut context = ff::codec::context::Context::new_with_codec(codec)
        .encoder()
        .video()
        .unwrap();
    context.set_width(WIDTH);
    context.set_height(HEIGHT);
    context.set_format(ff::format::Pixel::YUV420P);
    context.set_time_base((1, 10));
    context.set_gop(gop);
    context.set_max_b_frames(0);
    let mut options = ff::Dictionary::new();
    options.set("preset", "ultrafast");
    options.set("crf", "18");
    if encoder == "libx265" {
        options.set("x265-params", "bframes=0:repeat-headers=1:log-level=error");
    }
    let mut encoder = context.open_as_with(codec, options).unwrap();
    let mut frames = Vec::new();
    let mut seed = 1u32;
    let take = |encoder: &mut ff::encoder::Video, frames: &mut Vec<Vec<u8>>| {
        let mut packet = ff::Packet::empty();
        while encoder.receive_packet(&mut packet).is_ok() {
            frames.push(packet.data().unwrap().to_vec());
        }
    };
    for n in 0..count {
        let mut picture = ff::frame::Video::new(ff::format::Pixel::YUV420P, WIDTH, HEIGHT);
        for plane in 0..3 {
            let stride = picture.stride(plane);
            let (w, h) = (picture.plane_width(plane), picture.plane_height(plane));
            let data = picture.data_mut(plane);
            for y in 0..h as usize {
                for x in 0..w as usize {
                    seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                    let grain = if noise { (seed >> 24) as usize } else { 0 };
                    data[y * stride + x] = (x + y + 3 * n + grain) as u8;
                }
            }
        }
        picture.set_pts(Some(n as i64));
        encoder.send_frame(&picture).unwrap();
        take(&mut encoder, &mut frames);
    }
    encoder.send_eof().unwrap();
    take(&mut encoder, &mut frames);
    assert_eq!(frames.len(), count);
    frames
}

fn write_recording(path: &Path, frames: &[(u64, Vec<u8>)]) {
    write_recording_as(path, frames, "h264");
}

/// A recording whose video messages name `format` (`h264`, `h265`).
fn write_recording_as(path: &Path, frames: &[(u64, Vec<u8>)], format: &str) {
    let mut writer = mcap::Writer::new(std::fs::File::create(path).unwrap()).unwrap();
    let schema = writer
        .add_schema("foxglove.CompressedVideo", "protobuf", &[])
        .unwrap();
    let channel = writer
        .add_channel(schema, "front_video", "protobuf", &BTreeMap::new())
        .unwrap();
    for (sequence, (time, data)) in frames.iter().enumerate() {
        let message = CompressedVideo {
            data: data.clone(),
            format: format.into(),
            ..Default::default()
        };
        let header = MessageHeader {
            channel_id: channel,
            sequence: sequence as u32,
            log_time: *time,
            publish_time: *time,
        };
        writer
            .write_to_known_channel(&header, &message.write_to_bytes().unwrap())
            .unwrap();
    }
    writer.finish().unwrap();
}

fn convert(input: &Path, out: PathBuf, reencode: Option<Reencode>, split: Option<u64>) -> Summary {
    let options = Options {
        out_dir: out,
        join: true,
        start: None,
        end: None,
        split_bytes: split,
        reencode,
    };
    convert::convert(
        &[input.to_path_buf()],
        &options,
        &mut |_| {},
        &AtomicBool::new(false),
    )
    .unwrap()
}

/// What FFmpeg reads back from one MP4.
struct Read {
    codec: ff::codec::Id,
    tag: [u8; 4],
    width: u32,
    height: u32,
    /// Every frame's time in nanoseconds from the first, in playing order.
    times: Vec<u64>,
    /// Pictures the file decodes to.
    decoded: usize,
    /// Sum of the stored frames' sizes.
    video_bytes: u64,
}

fn read(path: &Path) -> Read {
    let mut input = ff::format::input(path).unwrap();
    let stream = input.stream(0).unwrap();
    let time_base = stream.time_base();
    let parameters = stream.parameters();
    // SAFETY: the parameters belong to the open input and are only read here.
    let tag = unsafe { (*parameters.as_ptr()).codec_tag }.to_le_bytes();
    let mut decoder = ff::codec::context::Context::from_parameters(parameters)
        .unwrap()
        .decoder()
        .video()
        .unwrap();
    let (width, height) = (decoder.width(), decoder.height());
    let codec = decoder.id();
    let mut ticks = Vec::new();
    let mut decoded = 0;
    let mut video_bytes = 0;
    let mut picture = ff::frame::Video::empty();
    for (_, packet) in input.packets() {
        ticks.push(packet.pts().unwrap());
        video_bytes += packet.size() as u64;
        decoder.send_packet(&packet).unwrap();
        while decoder.receive_frame(&mut picture).is_ok() {
            decoded += 1;
        }
    }
    decoder.send_eof().unwrap();
    while decoder.receive_frame(&mut picture).is_ok() {
        decoded += 1;
    }
    ticks.sort();
    let (num, den) = (
        time_base.numerator() as i128,
        time_base.denominator() as i128,
    );
    let times = ticks
        .iter()
        .map(|t| ((*t - ticks[0]) as i128 * num * 1_000_000_000 / den) as u64)
        .collect();
    Read {
        codec,
        tag,
        width,
        height,
        times,
        decoded,
        video_bytes,
    }
}

/// Fast settings that always keep the re-encode, so tests see the encoder's own output.
fn settings(codec: Codec) -> Reencode {
    Reencode {
        effort: "ultrafast",
        keep_if_smaller: false,
        target: None,
        ..reencode::same_quality(codec)
    }
}

/// One tick of the MP4's 90 kHz clock.
const TICK_NS: u64 = S / 90_000 + 1;

#[test]
fn reencoding_keeps_every_frame_at_its_copied_time() {
    let source = camera_frames(60, 12, false);
    // Uneven spacing, a two-minute pause and a clock that jumps back an hour: the copy
    // keeps the pause and carries on after the jump; a re-encode must do the same.
    let mut time = T0;
    let mut frames = Vec::new();
    for (n, data) in source.into_iter().enumerate() {
        time += match n {
            0 => 0,
            24 => 2 * 60 * S,
            48 => 0,
            _ => 90_000_000 + (n as u64 % 3) * 7_000_000,
        };
        if n == 48 {
            time -= 3600 * S;
        }
        frames.push((time, data));
    }
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("cam.mcap");
    write_recording(&input, &frames);
    let copied = convert(&input, dir.path().join("copy"), None, None);
    assert_eq!(copied.converted, 1, "{:?}", copied.rows);
    let copy = read(&dir.path().join("copy").join(&copied.rows[0].file_name));
    assert_eq!(copy.times.len(), 60);

    for (codec, id, tag) in [
        (Codec::H265, ff::codec::Id::HEVC, *b"hvc1"),
        (Codec::H264, ff::codec::Id::H264, *b"avc1"),
    ] {
        let out = dir.path().join(format!("{codec:?}"));
        let summary = convert(&input, out.clone(), Some(settings(codec)), None);
        assert_eq!(summary.rows.len(), 1, "{:?}", summary.rows);
        let row = &summary.rows[0];
        assert_eq!(row.file_name, copied.rows[0].file_name, "{codec:?}");
        assert_eq!(
            (row.start, row.end),
            (copied.rows[0].start, copied.rows[0].end)
        );
        assert_eq!(row.status, "OK");
        let got = read(&out.join(&row.file_name));
        assert_eq!((got.codec, got.tag), (id, tag), "{codec:?}");
        assert_eq!((got.width, got.height), (WIDTH, HEIGHT));
        assert_eq!(got.decoded, 60, "{codec:?} decodes to every frame");
        assert_eq!(got.times.len(), copy.times.len(), "{codec:?}");
        for (n, (a, b)) in got.times.iter().zip(&copy.times).enumerate() {
            assert!(
                a.abs_diff(*b) <= TICK_NS,
                "{codec:?} frame {n} at {a} ns, the copy has it at {b} ns"
            );
        }
    }
}

#[test]
fn frames_that_cannot_be_decoded_are_left_out_and_counted() {
    let source = camera_frames(20, 10, false);
    // An access unit delimiter alone holds no picture: the decoder gives nothing for it.
    let empty = vec![0, 0, 0, 1, 0x09, 0xf0];
    let mut frames: Vec<(u64, Vec<u8>)> = Vec::new();
    for (n, data) in source.into_iter().enumerate() {
        frames.push((T0 + n as u64 * 2 * S / 10, data));
        if n == 4 || n == 14 {
            frames.push((T0 + (2 * n as u64 + 1) * S / 10, empty.clone()));
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("cam.mcap");
    write_recording(&input, &frames);
    let out = dir.path().join("out");
    let summary = convert(&input, out.clone(), Some(settings(Codec::H265)), None);
    assert_eq!(summary.converted, 1);
    assert_eq!(
        summary.rows[0].status,
        "OK (2 frames left out: they could not be decoded)"
    );
    let got = read(&out.join(&summary.rows[0].file_name));
    assert_eq!((got.times.len(), got.decoded), (20, 20));
    // The picture before a left-out frame stays up until the next one.
    assert!(got.times[5].abs_diff(got.times[4] + 2 * S / 10) <= TICK_NS);
}

#[test]
fn a_reencoded_video_is_split_before_it_passes_the_size_limit() {
    let source = camera_frames(120, 15, true);
    let frames: Vec<(u64, Vec<u8>)> = source
        .into_iter()
        .enumerate()
        .map(|(n, data)| (T0 + n as u64 * S / 10, data))
        .collect();
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("cam.mcap");
    write_recording(&input, &frames);
    for codec in [Codec::H265, Codec::H264] {
        let whole = convert(
            &input,
            dir.path().join(format!("{codec:?}-whole")),
            Some(settings(codec)),
            None,
        );
        let whole = read(
            &dir.path()
                .join(format!("{codec:?}-whole"))
                .join(&whole.rows[0].file_name),
        );
        let limit = whole.video_bytes / 3;
        let out = dir.path().join(format!("{codec:?}-split"));
        let summary = convert(&input, out.clone(), Some(settings(codec)), Some(limit));
        assert!(summary.rows.len() >= 3, "{codec:?}: {:?}", summary.rows);
        let mut frames = 0;
        for row in &summary.rows {
            assert!(row.file_name.contains("_part"), "{}", row.file_name);
            let part = read(&out.join(&row.file_name));
            assert!(
                part.video_bytes <= limit,
                "{codec:?} {} holds {} bytes of video, the limit is {limit}",
                row.file_name,
                part.video_bytes
            );
            assert_eq!(part.decoded, part.times.len());
            frames += part.times.len();
        }
        assert_eq!(frames, 120, "{codec:?}: every frame is in one of the parts");
    }
}

#[test]
fn a_reencoded_picture_shrinks_to_the_height_asked_for() {
    let source = camera_frames(10, 10, false);
    let frames: Vec<(u64, Vec<u8>)> = source
        .into_iter()
        .enumerate()
        .map(|(n, data)| (T0 + n as u64 * S / 10, data))
        .collect();
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("cam.mcap");
    write_recording(&input, &frames);
    let out = dir.path().join("out");
    let reencode = Reencode {
        max_height: Some(60),
        ..settings(Codec::H264)
    };
    let summary = convert(&input, out.clone(), Some(reencode), None);
    let got = read(&out.join(&summary.rows[0].file_name));
    assert_eq!((got.width, got.height, got.decoded), (80, 60, 10));
}

/// Compares two folders converted from the same recordings, one copied and one
/// re-encoded: same files, every frame there, each at its copied time.
#[test]
#[ignore = "needs MCAP2MP4_COPIED and MCAP2MP4_REENCODED folders"]
fn reencoded_folder_matches_copied_folder() {
    let folder = |name: &str| PathBuf::from(std::env::var(name).expect(name));
    let (copied, reencoded) = (folder("MCAP2MP4_COPIED"), folder("MCAP2MP4_REENCODED"));
    mcap2mp4::init().unwrap();
    let mut names: Vec<String> = std::fs::read_dir(&copied)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
        .filter(|n| n.ends_with(".mp4"))
        .collect();
    names.sort();
    assert!(!names.is_empty());
    for name in names {
        let (a, b) = (copied.join(&name), reencoded.join(&name));
        let (copy, got) = (read(&a), read(&b));
        let worst = got
            .times
            .iter()
            .zip(&copy.times)
            .map(|(x, y)| x.abs_diff(*y))
            .max()
            .unwrap_or(0);
        println!(
            "{name}: {:?} {} {}x{}, {} frames ({} decoded) vs {} copied, worst time difference {worst} ns, {:.1} MB vs {:.1} MB",
            got.codec,
            String::from_utf8_lossy(&got.tag),
            got.width,
            got.height,
            got.times.len(),
            got.decoded,
            copy.times.len(),
            std::fs::metadata(&b).unwrap().len() as f64 / 1e6,
            std::fs::metadata(&a).unwrap().len() as f64 / 1e6,
        );
        assert_eq!(got.times.len(), copy.times.len(), "{name}");
        assert_eq!(got.decoded, got.times.len(), "{name}");
        assert!(worst <= TICK_NS, "{name}");
    }
}

#[test]
fn cancelling_a_reencode_leaves_no_partial_file() {
    let source = camera_frames(40, 10, false);
    let dir = tempfile::tempdir().unwrap();
    let mut inputs = Vec::new();
    for (i, half) in source.chunks(20).enumerate() {
        let frames: Vec<(u64, Vec<u8>)> = half
            .iter()
            .enumerate()
            .map(|(n, data)| (T0 + (i * 20 + n) as u64 * S / 10, data.clone()))
            .collect();
        let path = dir.path().join(format!("cam_{i}.mcap"));
        write_recording(&path, &frames);
        inputs.push(path);
    }
    let out = dir.path().join("out");
    let options = Options {
        out_dir: out.clone(),
        join: true,
        start: None,
        end: None,
        split_bytes: None,
        reencode: Some(Reencode {
            keep_if_smaller: true,
            ..settings(Codec::H265)
        }),
    };
    let cancel = AtomicBool::new(false);
    // Cancel once the first recording has been read, half-way through the joined video.
    let result = convert::convert(
        &inputs,
        &options,
        &mut |event| {
            if let convert::Event::Progress { done: 1, .. } = event {
                cancel.store(true, std::sync::atomic::Ordering::Relaxed);
            }
        },
        &cancel,
    );
    assert!(result.unwrap_err().is::<convert::Cancelled>());
    assert_eq!(file_names(&out), Vec::<String>::new());
    // The run's log says how it ended.
    let log = std::fs::read_to_string(out.join(mcap2mp4::applog::CONVERSION_LOG_NAME)).unwrap();
    assert!(log.trim_end().ends_with("result: stopped"), "{log}");
}

#[test]
fn the_viewer_opens_a_reencoded_h265_video() {
    // Long enough for the encoder to place a second keyframe (x265 does every 250 frames).
    const FRAMES: usize = 270;
    let frames: Vec<_> = camera_frames(FRAMES, 10, false)
        .into_iter()
        .enumerate()
        .map(|(n, data)| (T0 + n as u64 * 100_000_000, data))
        .collect();
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("cam.mcap");
    write_recording(&input, &frames);
    let out = dir.path().join("h265");
    let summary = convert(&input, out.clone(), Some(settings(Codec::H265)), None);
    let video = out.join(&summary.rows[0].file_name);

    let library = mcap2mp4::library::Library::open(
        std::slice::from_ref(&video),
        &mut |_, _| {},
        &AtomicBool::new(false),
    )
    .unwrap();
    let camera = &library.cameras[0];
    assert!(camera.is_video);
    assert_eq!(camera.format, "h265");
    assert_eq!(camera.frames.len(), FRAMES);
    let codec = camera.codec.as_deref().unwrap();
    assert!(codec.starts_with("hvc1."), "{codec}");
    assert!(camera.frames[0].keyframe);
    // The encoder stores some frames ahead of frames shown before them. Their display
    // times must stay as written, one step apart once sorted, while the times frames are
    // found by never run backwards.
    let mut shown: Vec<u64> = camera.frames.iter().map(|f| f.shown).collect();
    assert!(camera.frames.windows(2).any(|w| w[1].shown < w[0].shown));
    assert!(camera.frames.windows(2).all(|w| w[1].time > w[0].time));
    shown.sort_unstable();
    for pair in shown.windows(2) {
        assert!(
            pair[1].abs_diff(pair[0] + 100_000_000) <= TICK_NS,
            "{pair:?}"
        );
    }

    // Every frame handed to the window decodes, starting from the first keyframe, as the
    // web view's decoder would get them. Then the same from a later keyframe, as after a
    // jump: frames after it must not need frames before it.
    let mut decoder = ff::codec::Context::new_with_codec(
        ff::decoder::find(ff::codec::Id::HEVC).expect("an H.265 decoder"),
    )
    .decoder()
    .video()
    .unwrap();
    let mut sizes = Vec::new();
    let mut picture = ff::frame::Video::empty();
    for index in 0..camera.frames.len() {
        let bytes = library.frame(0, index).unwrap();
        decoder.send_packet(&ff::Packet::copy(&bytes)).unwrap();
        while decoder.receive_frame(&mut picture).is_ok() {
            sizes.push((picture.width(), picture.height()));
        }
    }
    decoder.send_eof().unwrap();
    while decoder.receive_frame(&mut picture).is_ok() {
        sizes.push((picture.width(), picture.height()));
    }
    assert_eq!(sizes, vec![(WIDTH, HEIGHT); FRAMES]);

    let later = (1..camera.frames.len())
        .find(|&i| camera.frames[i].keyframe)
        .expect("a second keyframe");
    let mut decoder =
        ff::codec::Context::new_with_codec(ff::decoder::find(ff::codec::Id::HEVC).unwrap())
            .decoder()
            .video()
            .unwrap();
    let mut decoded = 0;
    for index in later..camera.frames.len() {
        decoder
            .send_packet(&ff::Packet::copy(&library.frame(0, index).unwrap()))
            .unwrap();
        while decoder.receive_frame(&mut picture).is_ok() {
            decoded += 1;
        }
    }
    decoder.send_eof().unwrap();
    while decoder.receive_frame(&mut picture).is_ok() {
        decoded += 1;
    }
    assert_eq!(decoded, camera.frames.len() - later, "from frame {later}");
}

#[test]
fn several_cameras_are_reencoded_at_once_with_every_frame_kept() {
    // Five cameras, each in its own folder (so they cannot join) and in two files that must
    // join into one video: five groups to share out.
    let source = camera_frames(24, 6, false);
    let dir = tempfile::tempdir().unwrap();
    let mut inputs = Vec::new();
    for camera in 0..5 {
        let folder = dir.path().join(format!("recorder{camera}"));
        std::fs::create_dir(&folder).unwrap();
        for half in 0..2 {
            let frames: Vec<_> = source[half * 12..(half + 1) * 12]
                .iter()
                .enumerate()
                .map(|(n, data)| (T0 + ((half * 12 + n) as u64) * 100_000_000, data.clone()))
                .collect();
            let path = folder.join(format!("cam_{half}.mcap"));
            write_recording(&path, &frames);
        }
        inputs.push(folder);
    }
    let out = dir.path().join("out");
    let options = Options {
        out_dir: out.clone(),
        join: true,
        start: None,
        end: None,
        split_bytes: None,
        reencode: Some(settings(Codec::H265)),
    };
    let mut done = Vec::new();
    let summary = convert::convert(
        &inputs,
        &options,
        &mut |event| {
            if let convert::Event::Progress { done: n, total } = event {
                done.push((n, total));
            }
        },
        &AtomicBool::new(false),
    )
    .unwrap();
    assert_eq!(summary.converted, 5, "{:?}", summary.rows);
    // Every camera has the same name and start, so all but one get a number: the names
    // were chosen one at a time even though the cameras finished together.
    let mut names: Vec<_> = summary.rows.iter().map(|r| r.file_name.clone()).collect();
    names.sort();
    names.dedup();
    assert_eq!(names.len(), 5, "{names:?}");
    for row in &summary.rows {
        assert_eq!(row.status, "OK");
        assert_eq!(
            read(&out.join(&row.file_name)).decoded,
            24,
            "{}",
            row.file_name
        );
    }
    // Progress counts every file once, in order, out of all of them.
    assert_eq!(done, (1..=10).map(|n| (n, 10)).collect::<Vec<_>>());
}

#[test]
fn a_video_is_kept_as_recorded_when_reencoding_would_not_make_it_smaller() {
    let frames: Vec<_> = camera_frames(24, 6, false)
        .into_iter()
        .enumerate()
        .map(|(n, data)| (T0 + n as u64 * 100_000_000, data))
        .collect();
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("cam.mcap");
    write_recording(&input, &frames);
    let copied = convert(&input, dir.path().join("copy"), None, None);
    let copy = std::fs::read(dir.path().join("copy").join(&copied.rows[0].file_name)).unwrap();

    // Lossless re-encoding is always larger than the camera's video: the copy is kept,
    // exactly as a plain conversion writes it.
    let lossless = Reencode {
        crf: 0,
        keep_if_smaller: true,
        ..settings(Codec::H265)
    };
    let out = dir.path().join("lossless");
    let summary = convert(&input, out.clone(), Some(lossless), None);
    let row = &summary.rows[0];
    assert_eq!(
        row.status,
        "OK (kept as recorded: re-encoding would not have made it smaller)"
    );
    assert_eq!(std::fs::read(out.join(&row.file_name)).unwrap(), copy);

    // At the lowest quality the re-encode is far smaller and is the one kept.
    let rough = Reencode {
        crf: 51,
        keep_if_smaller: true,
        ..settings(Codec::H265)
    };
    let out = dir.path().join("rough");
    let summary = convert(&input, out.clone(), Some(rough), None);
    let row = &summary.rows[0];
    assert_eq!(row.status, "OK");
    let got = read(&out.join(&row.file_name));
    assert_eq!((got.codec, got.decoded), (ff::codec::Id::HEVC, 24));
    // Neither leaves its other file behind.
    for folder in ["lossless", "rough"] {
        let names = file_names(&dir.path().join(folder));
        assert_eq!(names.len(), 2, "{folder}: {names:?}");
    }
}

/// Converts frames at 10 a second with the same-quality search (fast, aiming at
/// `target`), beside a plain copy.
fn convert_measured(frames: Vec<Vec<u8>>, target: f64, dir: &Path) -> (Summary, PathBuf, Vec<u8>) {
    let frames: Vec<_> = frames
        .into_iter()
        .enumerate()
        .map(|(n, data)| (T0 + n as u64 * 100_000_000, data))
        .collect();
    let input = dir.join("cam.mcap");
    write_recording(&input, &frames);
    let copied = convert(&input, dir.join("copy"), None, None);
    let copy_path = dir.join("copy").join(&copied.rows[0].file_name);
    let measured = Reencode {
        effort: "ultrafast",
        target: Some(target),
        ..reencode::same_quality(Codec::H265)
    };
    let out = dir.join("measured");
    let summary = convert(&input, out.clone(), Some(measured), None);
    (
        summary,
        copy_path.clone(),
        std::fs::read(copy_path).unwrap(),
    )
}

/// Every file in a folder, so leftovers from measuring would show.
/// The files a run left in its output folder, other than its log (every run writes one,
/// even a stopped run: it says what happened).
fn file_names(folder: &Path) -> Vec<String> {
    let mut names: Vec<_> = std::fs::read_dir(folder)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
        .filter(|name| name != mcap2mp4::applog::CONVERSION_LOG_NAME)
        .collect();
    names.sort();
    names
}

#[test]
fn measuring_picks_a_crf_that_keeps_the_quality_for_the_whole_video() {
    // Smooth moving picture: easy to compress, so a high CRF still looks the same. More
    // frames than the sample, so the rest of the video follows the sample's choice.
    let dir = tempfile::tempdir().unwrap();
    let (summary, copy_path, _) = convert_measured(
        camera_frames(150, 10, false),
        reencode::SAME_QUALITY_SSIM,
        dir.path(),
    );
    let row = &summary.rows[0];
    let crf: u8 = row
        .status
        .strip_prefix("OK (re-encoded at CRF ")
        .and_then(|rest| rest.strip_suffix(')'))
        .unwrap_or_else(|| panic!("status: {}", row.status))
        .parse()
        .unwrap();
    assert!(crf > reencode::same_quality(Codec::H265).crf, "CRF {crf}");
    let video = dir.path().join("measured").join(&row.file_name);
    let got = read(&video);
    assert_eq!((got.codec, got.decoded), (ff::codec::Id::HEVC, 150));
    let (ssim, pictures) = mcap2mp4::quality::compare_videos(&copy_path, &video, None).unwrap();
    assert_eq!(pictures, 150);
    assert!(ssim >= reencode::SAME_QUALITY_SSIM - 0.005, "SSIM {ssim}");
    assert!(
        std::fs::metadata(&video).unwrap().len() < std::fs::metadata(&copy_path).unwrap().len()
    );
    assert_eq!(file_names(&dir.path().join("measured")).len(), 2);
}

#[test]
fn measuring_keeps_the_recording_when_nothing_is_both_as_good_and_smaller() {
    // A target no re-encode reaches: even the best CRF falls short, so nothing is kept
    // but the recording.
    let dir = tempfile::tempdir().unwrap();
    let (summary, _, copy) = convert_measured(camera_frames(40, 10, true), 0.999_99, dir.path());
    let row = &summary.rows[0];
    assert_eq!(
        row.status,
        "OK (kept as recorded: re-encoding would not have made it smaller)"
    );
    let out = dir.path().join("measured");
    assert_eq!(std::fs::read(out.join(&row.file_name)).unwrap(), copy);
    assert_eq!(file_names(&out).len(), 2, "{:?}", file_names(&out));
}

#[test]
fn a_video_harder_than_its_sample_is_checked_whole_and_kept_at_the_quality() {
    // The sample (the first 100 frames) is smooth; grain follows. A CRF chosen on the
    // sample alone would fall short on the rest.
    let mut frames = camera_frames(100, 10, false);
    frames.extend(camera_frames(80, 10, true));
    let dir = tempfile::tempdir().unwrap();
    let (summary, copy_path, copy) =
        convert_measured(frames, reencode::SAME_QUALITY_SSIM, dir.path());
    let row = &summary.rows[0];
    let video = dir.path().join("measured").join(&row.file_name);
    if row.status.contains("kept as recorded") {
        assert_eq!(std::fs::read(&video).unwrap(), copy);
    } else {
        assert!(row.status.contains("re-encoded at CRF"), "{}", row.status);
        let (ssim, pictures) = mcap2mp4::quality::compare_videos(&copy_path, &video, None).unwrap();
        assert_eq!(pictures, 180);
        assert!(
            ssim >= reencode::SAME_QUALITY_SSIM,
            "SSIM {ssim}: {}",
            row.status
        );
    }
    assert_eq!(file_names(&dir.path().join("measured")).len(), 2);
}

#[test]
fn h265_recordings_are_copied_played_and_reencoded() {
    // A camera that records H.265, 10 frames a second with uneven spacing.
    let frames: Vec<_> = h265_camera_frames(40, 10)
        .into_iter()
        .enumerate()
        .map(|(n, data)| {
            (
                T0 + n as u64 * 100_000_000 + (n as u64 % 3) * 7_000_000,
                data,
            )
        })
        .collect();
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("cam.mcap");
    write_recording_as(&input, &frames, "h265");

    // Copied as recorded: an H.265 MP4 tagged for Apple's players, every frame, each at
    // its recorded time.
    let copied = convert(&input, dir.path().join("copy"), None, None);
    assert_eq!(copied.rows[0].status, "OK", "{:?}", copied.rows);
    let copy_path = dir.path().join("copy").join(&copied.rows[0].file_name);
    let copy = read(&copy_path);
    assert_eq!((copy.codec, copy.tag), (ff::codec::Id::HEVC, *b"hvc1"));
    assert_eq!((copy.width, copy.height, copy.decoded), (WIDTH, HEIGHT, 40));
    for (n, (got, (time, _))) in copy.times.iter().zip(&frames).enumerate() {
        assert!(got.abs_diff(time - frames[0].0) <= TICK_NS, "frame {n}");
    }

    // Played: the viewer finds the camera's keyframes and names its stream for the decoder.
    let library = mcap2mp4::library::Library::open(
        std::slice::from_ref(&input),
        &mut |_, _| {},
        &AtomicBool::new(false),
    )
    .unwrap();
    let camera = &library.cameras[0];
    assert_eq!(camera.format, "h265");
    assert!(camera.codec.as_deref().unwrap().starts_with("hvc1."));
    assert_eq!(camera.frames.iter().filter(|f| f.keyframe).count(), 4);

    // Re-encoded, to either format, from H.265.
    for (codec, id) in [
        (Codec::H264, ff::codec::Id::H264),
        (Codec::H265, ff::codec::Id::HEVC),
    ] {
        let out = dir.path().join(format!("{codec:?}"));
        let summary = convert(&input, out.clone(), Some(settings(codec)), None);
        let got = read(&out.join(&summary.rows[0].file_name));
        assert_eq!((got.codec, got.decoded), (id, 40), "{codec:?}");
    }
}

#[test]
fn a_format_that_cannot_be_copied_is_reported() {
    let frames: Vec<_> = camera_frames(4, 2, false)
        .into_iter()
        .enumerate()
        .map(|(n, data)| (T0 + n as u64 * 100_000_000, data))
        .collect();
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("cam.mcap");
    write_recording_as(&input, &frames, "vp9");
    let summary = convert(&input, dir.path().join("out"), None, None);
    assert_eq!(
        summary.rows[0].status,
        "FAILED - vp9 video is not supported, only H.264 and H.265"
    );
}

#[test]
fn cancelling_while_the_quality_is_checked_stops_at_once_and_leaves_nothing() {
    let frames: Vec<_> = camera_frames(150, 10, false)
        .into_iter()
        .enumerate()
        .map(|(n, data)| (T0 + n as u64 * 100_000_000, data))
        .collect();
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("cam.mcap");
    write_recording(&input, &frames);
    let out = dir.path().join("out");
    let options = Options {
        out_dir: out.clone(),
        join: true,
        start: None,
        end: None,
        split_bytes: None,
        reencode: Some(Reencode {
            effort: "ultrafast",
            ..reencode::same_quality(Codec::H265)
        }),
    };
    let cancel = AtomicBool::new(false);
    let mut checking = false;
    let result = convert::convert(
        &[input],
        &options,
        &mut |event| {
            if let convert::Event::Log(line) = event {
                if line.contains("checking the quality") {
                    checking = true;
                    cancel.store(true, std::sync::atomic::Ordering::Relaxed);
                }
            }
        },
        &cancel,
    );
    assert!(checking, "the check was announced");
    assert!(result.unwrap_err().is::<convert::Cancelled>());
    // No video, copy, sample or retry file is left behind.
    assert_eq!(file_names(&out), Vec::<String>::new());
}

#[test]
fn a_reencoded_clip_starts_at_the_frame_asked_for_and_a_copied_one_at_the_keyframe_before() {
    // Keyframes every 10 frames; the clip asked for starts between frames 4 and 5 and
    // ends at frame 20. Re-encoded, it shows frames 5 to 20. Copied, or re-encoded but kept
    // as recorded because that was smaller, it shows frames 0 to 20: hiding frames 0 to 4
    // would take an edit list, which VLC 3 ignores.
    let frames: Vec<_> = camera_frames(30, 10, false)
        .into_iter()
        .enumerate()
        .map(|(n, data)| (T0 + n as u64 * 100_000_000, data))
        .collect();
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("cam.mcap");
    write_recording(&input, &frames);
    let frame = |n: u64| T0 + n * 100_000_000;
    let lossless = Reencode {
        crf: 0,
        keep_if_smaller: true,
        ..settings(Codec::H264)
    };
    for (name, reencode, first, status) in [
        (
            "copy",
            None,
            0,
            "OK (starts 0.45 s before the time asked for, at the keyframe before it)",
        ),
        ("reencoded", Some(settings(Codec::H264)), 5, "OK"),
        (
            "kept",
            Some(lossless),
            0,
            "OK (starts 0.45 s before the time asked for, at the keyframe before it; \
             kept as recorded: re-encoding would not have made it smaller)",
        ),
    ] {
        let out = dir.path().join(name);
        let options = Options {
            out_dir: out.clone(),
            join: true,
            start: Some(frame(4) + 50_000_000),
            end: Some(frame(20)),
            split_bytes: None,
            reencode,
        };
        let summary = convert::convert(
            std::slice::from_ref(&input),
            &options,
            &mut |_| {},
            &AtomicBool::new(false),
        )
        .unwrap();
        let row = &summary.rows[0];
        assert_eq!(
            (row.start, row.end),
            (Some(frame(first)), Some(frame(20))),
            "{name}"
        );
        assert_eq!(row.status, status, "{name}");
        let video = out.join(&row.file_name);
        // Every frame in the file is shown, the first at the start of the video.
        let shown = 21 - first as usize;
        let library = mcap2mp4::library::Library::open(
            std::slice::from_ref(&video),
            &mut |_, _| {},
            &AtomicBool::new(false),
        )
        .unwrap();
        let camera = &library.cameras[0];
        assert_eq!(camera.frames.len(), shown, "{name}");
        assert_eq!(camera.frames[0].shown, frame(first), "{name}");
        assert_eq!(read(&video).decoded, shown, "{name}");
    }
}

#[test]
fn clips_are_saved_one_per_range_or_joined_into_one_video() {
    // 60 frames, keyframes every 10. Two ranges: frames 5-14 and 35-44.
    let frames: Vec<_> = camera_frames(60, 10, false)
        .into_iter()
        .enumerate()
        .map(|(n, data)| (T0 + n as u64 * 100_000_000, data))
        .collect();
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("cam.mcap");
    write_recording(&input, &frames);
    let frame = |n: u64| T0 + n * 100_000_000;
    let ranges = [(frame(35), frame(44)), (frame(5), frame(14))];
    let shown = |video: &Path| read(video).decoded;

    let apart = dir.path().join("apart");
    let summary = mcap2mp4::clips::save(
        std::slice::from_ref(&input),
        &ranges,
        &apart,
        None,
        false,
        &mut |_| {},
        &AtomicBool::new(false),
    )
    .unwrap();
    assert_eq!(summary.converted, 2);
    for row in &summary.rows {
        // Each copied clip starts at the keyframe before its range: frames 0-14, 30-44.
        assert_eq!(shown(&apart.join(&row.file_name)), 15, "{}", row.file_name);
    }
    // One manifest lists both.
    let manifest = std::fs::read_to_string(apart.join(convert::MANIFEST_NAME)).unwrap();
    assert_eq!(manifest.lines().count(), 3, "{manifest}");

    let joined = dir.path().join("joined");
    let summary = mcap2mp4::clips::save(
        &[input],
        &ranges,
        &joined,
        None,
        true,
        &mut |_| {},
        &AtomicBool::new(false),
    )
    .unwrap();
    assert_eq!(summary.rows.len(), 1, "{:?}", summary.rows);
    let row = &summary.rows[0];
    assert!(row.file_name.ends_with("_joined.mp4"), "{}", row.file_name);
    assert!(
        row.status.starts_with("OK (joined from 2 clips"),
        "{}",
        row.status
    );
    assert_eq!((row.start, row.end), (Some(frame(0)), Some(frame(44))));
    let video = joined.join(&row.file_name);
    assert_eq!(shown(&video), 15 + 15);
    let times = read(&video).times;
    let gaps: Vec<u64> = times.windows(2).map(|w| w[1] - w[0]).collect();
    assert!(
        gaps.iter().all(|&g| g.abs_diff(100_000_000) <= TICK_NS),
        "no pause between the clips: {gaps:?}"
    );
    // Only the joined video and the manifest are left.
    assert_eq!(file_names(&joined).len(), 2, "{:?}", file_names(&joined));
}
