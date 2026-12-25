<div align="center">

<img src="icons/128x128@2x.png" width="112" alt="mcap2mp4 icon">

# mcap2mp4

Turns MCAP camera recordings into MP4s.

[![CI](https://github.com/damasonoyola/mcap2mp4/actions/workflows/ci.yml/badge.svg)](https://github.com/damasonoyola/mcap2mp4/actions/workflows/ci.yml)
![macOS](https://img.shields.io/badge/macOS-Apple%20silicon-111?logo=apple)
![Windows](https://img.shields.io/badge/Windows-x64-0078D4?logo=windows)
![Linux](https://img.shields.io/badge/Linux-x86--64-FCC624?logo=linux&logoColor=black)
![Rust](https://img.shields.io/badge/Rust-Tauri%202-B7410E?logo=rust)

<img src="docs/images/hero.gif" width="720" alt="Four cameras of one recording playing in sync">

<sub>Four cameras from one recording, converted with mcap2mp4. The footage is a generated test scene.</sub>

</div>

## What it is

Robots/vehicles record their cameras into [MCAP](https://mcap.dev) files i.e. ROS. You can't just open those in a video player, so getting a clip out involves foxglove or other annoying methods.

mcap2mp4 is a desktop app for Mac, Windows and Linux that does it for you. Drop in a folder of recordings and you get one MP4 per camera, joined across files, with every frame at the time it was recorded, based off foxglove topics. The video is copied as recorded, not re-encoded, so it's fast and nothing is lost.

It also does:

- **View** all cameras side by side on one clock, with a timeline, speed control and Save Picture
- **Clips** marked on the timeline, saved separately or joined into one video per camera
- **Smaller videos** by re-encoding with x265 or x264 at the same quality to the eye (checked with SSIM, see below)
- **Time window** so you only get the part you need
- **Split by size** for chat apps that cap uploads
- **Damaged files** still give every complete frame up to where the recording was cut off
- **A manifest and log** with every run, so whoever gets the videos can see how they were made

## Screenshots

<table>
<tr>
<td width="50%"><img src="docs/images/convert.png" alt="Convert tab listing four cameras with thumbnails"><br><sub>Every camera in the recordings, with its time span, length and size.</sub></td>
<td width="50%"><img src="docs/images/view.png" alt="View tab playing four cameras with a clip marked"><br><sub>All cameras playing together, with a clip marked.</sub></td>
</tr>
<tr>
<td width="50%"><img src="docs/images/options.png" alt="Options sheet"><br><sub>Options.</sub></td>
<td width="50%"><img src="docs/images/done.png" alt="Conversion finished"><br><sub>Done. One MP4 per camera.</sub></td>
</tr>
</table>

## How it works

```mermaid
flowchart LR
    A[".mcap files"] --> B["Reader"]
    B --> C["Frame index<br/><sub>every frame of every camera</sub>"]
    C --> D{"Copy or<br/>re-encode?"}
    D -- copy --> E["MP4 writer<br/><sub>FFmpeg</sub>"]
    D -- smaller --> F["x264 / x265"]
    F --> G["SSIM check"]
    G --> E
    E --> H[".mp4 + manifest"]
    C --> V["Viewer"]
```

The reader memory-maps each recording and goes through it record by record, so frames are slices of the file and never get copied. Cameras are found by message type (`foxglove.CompressedVideo`), not by name.

Recordings are messy. Files overlap, clocks jump, cameras drop out. Every frame keeps its recorded time. A gap under five minutes stays in the video as a pause, a longer one starts a new video, and after a gap writing waits for the next keyframe since the frames before it can't be decoded. A camera that changes picture size also starts a new video.

Frames are written straight into the MP4 through FFmpeg as they come in, so memory doesn't grow with video length. H.264 and H.265 only differ in a small `Format` type (keyframes, parameter sets, decoder, MP4 tag), so the rest of the code doesn't care which one a camera records.

For smaller videos the right quality setting depends on the footage, so it isn't hardcoded. The first 100 frames are encoded at a few CRF values and the highest one that still scores SSIM 0.98 against the camera's pictures is used. Then the whole video is checked and encoded again lower if it misses. If it can't get smaller, the original is kept. SSIM is computed the same way as FFmpeg's `ssim` filter so the numbers can be checked against it. Cameras re-encode in parallel, as many as the computer's cores and memory allow.

Copied clips have to start on a keyframe, so they start at the one just before your mark and the app tells you how much earlier. Re-encoded clips start on the exact frame. (I first hid the lead-in with an MP4 edit list, then found out VLC ignores those.)

The window is a web page in the system's web view (Tauri) with the Rust engine behind it. The page can only ask the engine for work. It never touches files itself.

### Stack

- Rust, about 8,200 lines for the engine. Plain JavaScript, HTML and CSS, about 2,100 lines, for the window.
- [Tauri 2](https://tauri.app) for the app shell
- FFmpeg 9.1 compiled from source with x264 and x265
- The [`mcap`](https://crates.io/crates/mcap) crate, plus a small protobuf reader so video bytes aren't copied
- 108 tests, covering the conversion rules, H.264/H.265 parsing, SSIM, and end-to-end re-encoding on video made with x264
- GitHub Actions builds, lints and tests on macOS, Windows and Linux. A version tag builds the installers and drafts a release with SHA-256 checksums.
- FFmpeg, x264, x265 and the Tauri CLI are pinned by commit or version so builds are repeatable

## Install

Get the file for your system from [Releases](https://github.com/damasonoyola/mcap2mp4/releases): `.dmg` for Mac (Apple silicon), `.exe` for Windows (64-bit), `.AppImage` for Linux (x86-64).

The apps aren't signed with a developer certificate yet. On Mac, open it once, then go to System Settings > Privacy & Security and click Open Anyway. On Windows, click More info > Run anyway. Checksums are on each release.

## Command line

Same engine, no window:

```console
$ mcap2mp4 info harbor_loop
harbor_loop/harbor_loop_2026-06-14_14-00-00_0.mcap
  bow: 450 frames, h264, 2026-06-14 14:00:00 to 2026-06-14 14:00:29 UTC (29.9s)
  port: 450 frames, h264, 2026-06-14 14:00:00 to 2026-06-14 14:00:29 UTC (29.9s)
  ...

$ mcap2mp4 convert harbor_loop
    -> bow_2026-06-14T14-00-00Z.mp4 (1350 frames, 89.9s, 3.7 MB)
    -> port_2026-06-14T14-00-00Z.mp4 (1350 frames, 89.9s, 3.3 MB)
    -> starboard_2026-06-14T14-00-00Z.mp4 (1350 frames, 89.9s, 3.3 MB)
    -> stern_2026-06-14T14-00-00Z.mp4 (1350 frames, 89.9s, 5.7 MB)
Done. 4 video(s) written, 0 failed, 0 empty.
Manifest: harbor_loop/mp4/video_manifest.csv
```

<details>
<summary>All <code>convert</code> options</summary>

```text
  -o, --out <OUT>       Folder for the videos [default: an "mp4" folder next to the first input]
      --separate        Write one video per recording file instead of joining each camera's files
      --start <START>   Keep only video from this time on (UTC), e.g. "2026-01-02 03:04:05"
      --end <END>       Keep only video up to this time (UTC)
      --split-gb <GB>   Start a new file before a video passes this size, e.g. 1 for chat uploads
      --smaller         Re-encode to make videos smaller at the same quality (slow)
      --codec <CODEC>   Video format when re-encoding [default: h265] [possible values: h264, h265]
      --crf <CRF>       Re-encoding quality number to use instead of searching for one
      --effort <NAME>   Re-encoding speed instead of medium: slower gives smaller files
      --max-height <N>  Shrink the picture to at most this many lines high when re-encoding
```

`mcap2mp4 window <folders>` opens the window with recordings already loaded.

</details>

## Building

Needs Rust, a C/C++ compiler, `cmake`, `pkg-config`, and `nasm` on x86-64.

```sh
eval "$(tools/build_encoders.sh "$PWD/target/encoders")"
cargo build --release
cargo test --release
```

The first build compiles FFmpeg, so it takes a few minutes. Windows uses a prebuilt FFmpeg instead, see `.github/workflows/ci.yml`.

## License

mcap2mp4 links FFmpeg built with x264 and x265, so the built program is under the GPL. License file to be added.
