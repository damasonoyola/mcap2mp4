//! Tests that need real footage, so they only run when asked:
//!
//!   MCAP2MP4_SAMPLE=/path/to/recording.mcap cargo test --release -- --ignored
//!
//! Recordings are never stored in the repository. One recording's frames are looped with
//! made-up times to build the cases no real recording on hand covers: a video larger than
//! 4 GB (about 4.5 GB of disk), and breaks in the recording.
//!
//! Set MCAP2MP4_KEEP=/path/to/large.mp4 to keep the large video for a look with other players.

use ffmpeg_next as ff;
use foxglove_protos::foxglove::CompressedVideo::CompressedVideo;
use mcap::records::MessageHeader;
use mcap2mp4::convert::{self, Options};
use mcap2mp4::mp4in::read_mp4;
use mcap2mp4::mp4out::{self, Mp4Writer};
use mcap2mp4::{h264, reader};
use protobuf::Message as _;
use std::collections::BTreeMap;
use std::fs::File;
use std::io::BufWriter;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

const TARGET_BYTES: u64 = 4_400_000_000;
const FRAME_GAP_NS: u64 = 50_000_000;

/// The sample recording's frames, starting at the first keyframe that can begin a video.
fn sample_frames() -> Vec<Vec<u8>> {
    let sample = std::env::var("MCAP2MP4_SAMPLE").expect("set MCAP2MP4_SAMPLE to a recording");
    mcap2mp4::init().unwrap();
    let mut frames: Vec<Vec<u8>> = Vec::new();
    reader::read_video(Path::new(&sample), |frame| {
        frames.push(frame.data.to_vec());
        Ok(())
    })
    .unwrap();
    let first = frames
        .iter()
        .position(|f| h264::is_keyframe(f) && h264::parameter_sets(f).is_some())
        .expect("the recording has a keyframe with parameter sets");
    frames.split_off(first)
}

/// Writes a recording with one camera whose frames carry the given times.
fn write_recording(path: &Path, frames: &[(u64, &[u8])]) {
    let mut writer = mcap::Writer::new(BufWriter::new(File::create(path).unwrap())).unwrap();
    let schema = writer
        .add_schema("foxglove.CompressedVideo", "protobuf", &[])
        .unwrap();
    let channel = writer
        .add_channel(schema, "cam_video", "protobuf", &BTreeMap::new())
        .unwrap();
    for (sequence, (time, data)) in frames.iter().enumerate() {
        let message = CompressedVideo {
            data: data.to_vec(),
            format: "h264".into(),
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

/// Each frame's time in an MP4, in nanoseconds from its first frame.
fn frame_times(path: &Path) -> Vec<u64> {
    let mut input = ff::format::input(path).unwrap();
    let time_base = input.stream(0).unwrap().time_base();
    let (num, den) = (
        time_base.numerator() as u128,
        time_base.denominator() as u128,
    );
    input
        .packets()
        .map(|(_, packet)| (packet.pts().unwrap() as u128 * num * 1_000_000_000 / den) as u64)
        .collect()
}

fn length_prefixed_units(sample: &[u8]) -> Vec<&[u8]> {
    let mut units = Vec::new();
    let mut rest = sample;
    while rest.len() >= 4 {
        let n = u32::from_be_bytes([rest[0], rest[1], rest[2], rest[3]]) as usize;
        units.push(&rest[4..4 + n]);
        rest = &rest[4 + n..];
    }
    units
}

#[test]
#[ignore = "needs MCAP2MP4_SAMPLE and writes about 4.5 GB"]
fn video_larger_than_4_gb_reads_back_frame_for_frame() {
    let frames = sample_frames();

    let dir = tempfile::tempdir().unwrap();
    let path = std::env::var("MCAP2MP4_KEEP")
        .map(PathBuf::from)
        .unwrap_or_else(|_| dir.path().join("large.mp4"));
    let mut writer = Mp4Writer::create(
        &path,
        &h264::parameter_sets(&frames[0]).unwrap(),
        &mp4out::probe(&frames[0]).unwrap(),
        0,
    )
    .unwrap();
    let mut written = 0u64;
    while writer.bytes() < TARGET_BYTES {
        let frame = &frames[written as usize % frames.len()];
        writer
            .write(written * FRAME_GAP_NS, frame, h264::is_keyframe(frame))
            .unwrap();
        written += 1;
    }
    writer.finish(FRAME_GAP_NS).unwrap();
    let size = std::fs::metadata(&path).unwrap().len();
    assert!(size > u64::from(u32::MAX), "the file is only {size} bytes");

    // Read every frame back through FFmpeg's own MP4 reader.
    let mut input = ff::format::input(&path).unwrap();
    let time_base = input.stream(0).unwrap().time_base();
    let ticks_per_frame = FRAME_GAP_NS as i64 * i64::from(time_base.denominator())
        / (i64::from(time_base.numerator()) * 1_000_000_000);
    let mut read = 0u64;
    for (_, packet) in input.packets() {
        let source = &frames[read as usize % frames.len()];
        let expected: Vec<&[u8]> = h264::nal_units(source).collect();
        assert_eq!(
            length_prefixed_units(packet.data().unwrap()),
            expected,
            "frame {read} differs"
        );
        assert_eq!(
            packet.pts(),
            Some(read as i64 * ticks_per_frame),
            "frame {read} is at the wrong time"
        );
        assert_eq!(
            packet.is_key(),
            h264::is_keyframe(source),
            "frame {read} keyframe flag"
        );
        read += 1;
    }
    assert_eq!(read, written);
    println!(
        "{written} frames, {:.2} GB, read back identical",
        size as f64 / 1e9
    );
}

#[test]
#[ignore = "needs MCAP2MP4_SAMPLE"]
fn breaks_and_backwards_time() {
    const STEP: u64 = 50_000_000;
    const MINUTE: u64 = 60 * 1_000_000_000;
    const BURST: usize = 40;
    let sample = sample_frames();
    let start = 1_700_000_000 * 1_000_000_000;
    // Four bursts of frames. The second follows a 2-minute break, the third a 10-minute
    // break, and the fourth is stamped an hour before the third.
    let burst_starts = [
        start,
        start + 2 * MINUTE,
        start + 12 * MINUTE,
        start + 12 * MINUTE - 60 * MINUTE,
    ];
    let frames: Vec<(u64, &[u8])> = burst_starts
        .iter()
        .flat_map(|&burst| (0..BURST).map(move |i| burst + i as u64 * STEP))
        .zip(sample[..BURST].iter().cycle())
        .map(|(time, data)| (time, data.as_slice()))
        .collect();

    let dir = tempfile::tempdir().unwrap();
    let recording = dir.path().join("cam_1.mcap");
    write_recording(&recording, &frames);
    let options = Options {
        out_dir: dir.path().join("out"),
        join: true,
        start: None,
        end: None,
        split_bytes: None,
    };
    let summary =
        convert::convert(&[recording], &options, &mut |_| {}, &AtomicBool::new(false)).unwrap();

    let mut videos: Vec<(String, Vec<u64>)> = summary
        .rows
        .iter()
        .map(|row| {
            (
                row.file_name.clone(),
                frame_times(&options.out_dir.join(&row.file_name)),
            )
        })
        .collect();
    videos.sort();
    assert_eq!(videos.len(), 2, "{:#?}", summary.rows);
    let near = |got: u64, want: u64| got.abs_diff(want) < 1_000_000;

    let first = &videos[0].1;
    assert_eq!(
        first.len(),
        2 * BURST,
        "a 2-minute break stays in the video"
    );
    let pause = first[BURST] - first[BURST - 1];
    assert!(
        near(pause, 2 * MINUTE - (BURST as u64 - 1) * STEP),
        "the pause is {pause} ns"
    );

    let second = &videos[1].1;
    assert_eq!(
        second.len(),
        2 * BURST,
        "a 10-minute break starts a new video, and backwards time stays in it"
    );
    let carry_on = second[BURST] - second[BURST - 1];
    assert!(
        near(carry_on, STEP),
        "after the clock jumps back the video carries on; the gap is {carry_on} ns"
    );
    assert!(
        second.windows(2).all(|w| w[1] > w[0]),
        "the video's clock never runs backwards"
    );
}

#[test]
#[ignore = "needs MCAP2MP4_SAMPLE"]
fn mp4_reads_back_what_was_written() {
    let sample = std::env::var("MCAP2MP4_SAMPLE").expect("set MCAP2MP4_SAMPLE to a recording");
    mcap2mp4::init().unwrap();
    let mut source: Vec<(u64, Vec<u8>)> = Vec::new();
    reader::read_video(Path::new(&sample), |frame| {
        source.push((frame.log_time, frame.data.to_vec()));
        Ok(())
    })
    .unwrap();
    let first = source
        .iter()
        .position(|(_, f)| h264::is_keyframe(f) && h264::parameter_sets(f).is_some())
        .expect("the recording has a keyframe with parameter sets");
    let source = &source[first..];
    let start = source[0].0;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("round_trip.mp4");
    let mut writer = Mp4Writer::create(
        &path,
        &h264::parameter_sets(&source[0].1).unwrap(),
        &mp4out::probe(&source[0].1).unwrap(),
        start,
    )
    .unwrap();
    for (time, data) in source {
        writer.write(*time, data, h264::is_keyframe(data)).unwrap();
    }
    writer.finish(50_000_000).unwrap();

    let is_parameter_set = |unit: &[u8]| matches!(unit[0] & 0x1f, 7 | 8);
    let mut read = 0usize;
    let info = read_mp4(&path, |frame| {
        let (time, data) = &source[read];
        let wanted: Vec<&[u8]> = h264::nal_units(data).collect();
        let got: Vec<&[u8]> = h264::nal_units(frame.data).collect();
        // A keyframe may have gained the stream's SPS and PPS in front.
        let skip = if got.len() > wanted.len() {
            got.iter().take_while(|u| is_parameter_set(u)).count()
        } else {
            0
        };
        assert_eq!(&got[skip..], &wanted[..], "frame {read} differs");
        assert_eq!(frame.keyframe, h264::is_keyframe(data), "frame {read}");
        if frame.keyframe {
            assert!(h264::parameter_sets(frame.data).is_some(), "frame {read}");
            assert!(h264::codec_string(frame.data).is_some(), "frame {read}");
        }
        // The file's start has whole seconds only, so a frame's time is the recorded time
        // minus the first frame's sub-second part: compare the distance from the first frame.
        let from_first = frame.time - start / 1_000_000_000 * 1_000_000_000;
        let want = time - start;
        assert!(
            from_first.abs_diff(want) <= 1_000_000_000 / 90_000 + 1,
            "frame {read} is at {from_first} ns, wanted {want}"
        );
        read += 1;
        Ok(())
    })
    .unwrap();
    assert_eq!(read, source.len());
    assert_eq!(info.frames, source.len() as u64);
    assert_eq!(info.start, Some(start / 1_000_000_000 * 1_000_000_000));
    println!("{read} frames read back, start {:?}", info.start);
}
