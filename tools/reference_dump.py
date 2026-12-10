"""Dump what a reference Python reader extracts from MCAP files, for comparison with mcap2mp4.

Usage: reference_dump.py READER.py OUT_DIR FILE.mcap [FILE.mcap ...]

READER.py is a Python module with an `extract_frames(path)` function that returns
(frames, codec, truncated, error), where frames is a list of (log_time_ns, bytes).
`tools/mcap_reader.py` is one; any other reader with that function can be compared too.

Writes OUT_DIR/<file name>.frames.txt, one line per video frame in file order:
    <log_time_ns> <sha256 of the frame bytes>
and prints a one-line summary per file. The Rust tool's frame listing must match.

The reader is loaded from where it lives and is never copied or changed, so this always
compares against its current code.
"""

import hashlib
import importlib.util
import sys
from pathlib import Path

# The reader's folder may be read only: importing must not leave .pyc files in it.
sys.dont_write_bytecode = True


def load_reader(path: Path):
    spec = importlib.util.spec_from_file_location("reference_reader", path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def main() -> int:
    if len(sys.argv) < 4:
        print(__doc__)
        return 2
    reader = load_reader(Path(sys.argv[1]))
    out_dir = Path(sys.argv[2])
    out_dir.mkdir(parents=True, exist_ok=True)

    for name in sys.argv[3:]:
        path = Path(name)
        frames, codec, truncated, error = reader.extract_frames(path)
        out = out_dir / (path.name + ".frames.txt")
        with open(out, "w") as fh:
            for log_time, data in frames:
                fh.write(f"{log_time} {hashlib.sha256(data).hexdigest()}\n")
        print(
            f"{path.name}: frames={len(frames)} codec={codec} "
            f"truncated={truncated} error={error!r}"
        )
    return 0


if __name__ == "__main__":
    sys.exit(main())
