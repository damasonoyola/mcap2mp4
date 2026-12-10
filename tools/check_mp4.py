"""Check an MP4 made by mcap2mp4 against the recordings it came from.

Usage: check_mp4.py READER.py VIDEO.mp4 SOURCE.mcap [SOURCE.mcap ...]

READER.py is the reference Python reader: `tools/mcap_reader.py` (see reference_dump.py). The sources are given in
the order they were joined. The check is written separately from the converter, in another
language, so a mistake in one is unlikely to be repeated in the other. It confirms that:

  - the MP4 holds exactly the expected frames, unit for unit (SHA-256 per frame);
  - every frame sits at its recorded time, to within one tick of the MP4's clock. A frame
    recorded with a time at or before the previous frame's keeps its place in the stream
    and is expected one tick after that frame;
  - the frames marked as keyframes are the keyframes.

Expected frames are the source frames from the first keyframe that carries the stream's
parameter sets, skipping again to the next keyframe after any gap longer than a second.
A break longer than five minutes starts a new video; the MP4 is checked against the video
that begins with the same frame. When the recorded clock jumps back by more than a second,
the video carries on one frame spacing after the previous frame, again from a keyframe.
"""

import hashlib
import importlib.util
import struct
import sys
from pathlib import Path

sys.dont_write_bytecode = True

GAP_NS = 1_000_000_000
MAX_PAUSE_NS = 5 * 60 * 1_000_000_000
DEFAULT_STEP_NS = 100_000_000


def load_reader(path):
    spec = importlib.util.spec_from_file_location("reference_reader", path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def annexb_units(data):
    """Units of an Annex-B frame, start codes removed, trailing zero bytes trimmed."""
    units, i, start = [], data.find(b"\x00\x00\x01"), None
    while i != -1:
        if start is not None:
            units.append(data[start:i].rstrip(b"\x00"))
        start = i + 3
        i = data.find(b"\x00\x00\x01", start)
    if start is not None:
        units.append(data[start:].rstrip(b"\x00"))
    return [u for u in units if u]


def length_prefixed_units(sample):
    units, i = [], 0
    while i + 4 <= len(sample):
        (n,) = struct.unpack(">I", sample[i : i + 4])
        units.append(sample[i + 4 : i + 4 + n])
        i += 4 + n
    return units


def digest(units):
    h = hashlib.sha256()
    for u in units:
        h.update(struct.pack(">I", len(u)))
        h.update(u)
    return h.hexdigest()


def expected_videos(reader, sources):
    """The videos the sources should become: lists of (time in the video's clock, digest, keyframe)."""
    videos, out, started, last, have_sets = [], [], False, None, False
    shift, step = 0, DEFAULT_STEP_NS
    for source in sources:
        frames, _codec, _truncated, _error = reader.extract_frames(Path(source))
        for log_time, data in frames:
            units = annexb_units(data)
            types = {u[0] & 0x1F for u in units}
            key = 5 in types
            if last is not None:
                if out and log_time > last + MAX_PAUSE_NS:
                    videos.append(out)
                    out, started, shift, step = [], False, 0, DEFAULT_STEP_NS
                elif log_time + GAP_NS < last:
                    shift += last - log_time + step
                    started = False
                elif log_time > last + GAP_NS:
                    started = False
                elif log_time > last:
                    step = log_time - last
            last = log_time
            have_sets = have_sets or (key and {7, 8} <= types)
            if not started:
                if not (key and have_sets):
                    continue
                started = True
            out.append((log_time + shift, digest(units), key))
    if out:
        videos.append(out)
    return videos


def boxes(fh, start, end):
    while start + 8 <= end:
        fh.seek(start)
        size, kind = struct.unpack(">I4s", fh.read(8))
        header = 8
        if size == 1:
            (size,) = struct.unpack(">Q", fh.read(8))
            header = 16
        elif size == 0:
            size = end - start
        yield kind.decode("latin1"), start + header, start + size
        start += size


def find(fh, start, end, path):
    for kind, a, z in boxes(fh, start, end):
        if kind == path[0]:
            return (a, z) if len(path) == 1 else find(fh, a, z, path[1:])
    return None


def read_box(fh, span):
    fh.seek(span[0])
    return fh.read(span[1] - span[0])


def mp4_samples(path):
    """Yields (time in seconds, sample bytes, is keyframe) and returns nothing else."""
    size = Path(path).stat().st_size
    with open(path, "rb") as fh:
        top = [k for k, _, _ in boxes(fh, 0, size)]
        mdia = ["moov", "trak", "mdia"]
        stbl = mdia + ["minf", "stbl"]
        mdhd = read_box(fh, find(fh, 0, size, mdia + ["mdhd"]))
        timescale = struct.unpack(">I", mdhd[12:16] if mdhd[0] == 0 else mdhd[20:24])[0]

        stsz = read_box(fh, find(fh, 0, size, stbl + ["stsz"]))
        uniform, count = struct.unpack(">II", stsz[4:12])
        sizes = [uniform] * count if uniform else list(struct.unpack(f">{count}I", stsz[12 : 12 + 4 * count]))

        stts = read_box(fh, find(fh, 0, size, stbl + ["stts"]))
        (n,) = struct.unpack(">I", stts[4:8])
        times, t = [], 0
        for i in range(n):
            run, delta = struct.unpack(">II", stts[8 + 8 * i : 16 + 8 * i])
            for _ in range(run):
                times.append(t)
                t += delta

        stss_span = find(fh, 0, size, stbl + ["stss"])
        keys = set()
        if stss_span:
            stss = read_box(fh, stss_span)
            (n,) = struct.unpack(">I", stss[4:8])
            keys = set(struct.unpack(f">{n}I", stss[8 : 8 + 4 * n]))

        co64_span = find(fh, 0, size, stbl + ["co64"])
        if co64_span:
            raw = read_box(fh, co64_span)
            (n,) = struct.unpack(">I", raw[4:8])
            chunk_offsets = struct.unpack(f">{n}Q", raw[8 : 8 + 8 * n])
            offsets_kind = "co64 (64-bit)"
        else:
            raw = read_box(fh, find(fh, 0, size, stbl + ["stco"]))
            (n,) = struct.unpack(">I", raw[4:8])
            chunk_offsets = struct.unpack(f">{n}I", raw[8 : 8 + 4 * n])
            offsets_kind = "stco (32-bit)"

        stsc = read_box(fh, find(fh, 0, size, stbl + ["stsc"]))
        (n,) = struct.unpack(">I", stsc[4:8])
        runs = [struct.unpack(">III", stsc[8 + 12 * i : 20 + 12 * i]) for i in range(n)]

        info = {"top": top, "timescale": timescale, "samples": count, "offsets": offsets_kind, "size": size}
        yield info

        sample = 0
        for chunk_index, offset in enumerate(chunk_offsets, start=1):
            per_chunk = [r[1] for r in runs if r[0] <= chunk_index][-1]
            fh.seek(offset)
            for _ in range(per_chunk):
                if sample >= count:
                    return
                data = fh.read(sizes[sample])
                yield times[sample] / timescale, data, (sample + 1) in keys
                sample += 1


def main():
    if len(sys.argv) < 4:
        print(__doc__)
        return 2
    reader = load_reader(sys.argv[1])
    video, sources = sys.argv[2], sys.argv[3:]
    videos = expected_videos(reader, sources)

    stream = mp4_samples(video)
    info = next(stream)
    problems, checked, worst = [], 0, 0.0
    expected, first_time, previous_seconds, nudged = [], 0, 0.0, 0
    for i, (seconds, data, key) in enumerate(stream):
        checked += 1
        got = digest(length_prefixed_units(data))
        if i == 0:
            expected = next((v for v in videos if v[0][1] == got), videos[0] if videos else [])
            first_time = expected[0][0] if expected else 0
        if i >= len(expected):
            continue
        log_time, want, want_key = expected[i]
        if got != want:
            problems.append(f"frame {i}: content differs")
        want_seconds = (log_time - first_time) / 1e9
        if i > 0 and want_seconds <= previous_seconds:
            want_seconds = previous_seconds + 1 / info["timescale"]
            nudged += 1
        previous_seconds = want_seconds
        off = abs(seconds - want_seconds)
        worst = max(worst, off)
        if off > 1.5 / info["timescale"]:
            problems.append(f"frame {i}: time is off by {off * 1000:.3f} ms")
        if key != want_key:
            problems.append(f"frame {i}: keyframe flag is {key}, expected {want_key}")
    if checked != len(expected):
        problems.append(f"MP4 has {checked} frames, expected {len(expected)}")

    name = Path(video).name
    print(
        f"{name}: {checked} frames ({len(videos)} video(s) expected from these sources), "
        f"{info['size'] / 1e9:.2f} GB, layout {'/'.join(info['top'])}, "
        f"{info['offsets']}, clock 1/{info['timescale']} s, worst time error {worst * 1e6:.1f} us, "
        f"{nudged} frame(s) recorded out of time order"
    )
    for p in problems[:10]:
        print("  PROBLEM:", p)
    if len(problems) > 10:
        print(f"  ... and {len(problems) - 10} more")
    print("  PASS: frames, times and keyframes all match the source" if not problems else "  FAIL")
    return 1 if problems else 0


if __name__ == "__main__":
    sys.exit(main())
