"""A small MCAP video reader in plain Python, used only to check mcap2mp4's own reader.

It is written separately from the Rust reader, from the MCAP specification
(https://mcap.dev/spec), so a mistake in one is unlikely to be repeated in the other.
It needs nothing beyond Python, except for compressed chunks: `zstandard` or `lz4`.

`extract_frames(path)` returns (frames, codec, truncated, error):
  frames     list of (log_time_ns, frame bytes), in file order
  codec      the lower-cased `format` of the first video frame, or None
  truncated  True when the file ends before its end-of-data record (a cut-off recording)
  error      a message when reading stopped on something unreadable, else None
"""

import struct

MAGIC = b"\x89MCAP0\r\n"
SCHEMA, CHANNEL, MESSAGE, CHUNK, DATA_END = 0x03, 0x04, 0x05, 0x06, 0x0F
VIDEO_SCHEMA = "foxglove.CompressedVideo"


class _CutOff(Exception):
    pass


class _Bytes:
    """Reads little-endian fields from a buffer, raising _CutOff past its end."""

    def __init__(self, data, at=0, end=None):
        self.data, self.at, self.end = data, at, len(data) if end is None else end

    def take(self, count):
        if self.at + count > self.end:
            raise _CutOff
        start, self.at = self.at, self.at + count
        return self.data[start:self.at]

    def number(self, form):
        return struct.unpack("<" + form, self.take(struct.calcsize(form)))[0]

    def text(self):
        return bytes(self.take(self.number("I"))).decode("utf-8", "replace")


def _varint(data, at):
    value = shift = 0
    while True:
        byte = data[at]
        at += 1
        value |= (byte & 0x7F) << shift
        if byte < 0x80:
            return value, at
        shift += 7


def _video_fields(message):
    """The `data` (field 3) and `format` (field 4) of a foxglove.CompressedVideo message."""
    data, form, at = b"", "", 0
    try:
        while at < len(message):
            key, at = _varint(message, at)
            field, wire = key >> 3, key & 7
            if wire == 0:
                _, at = _varint(message, at)
            elif wire == 1:
                at += 8
            elif wire == 5:
                at += 4
            elif wire == 2:
                length, at = _varint(message, at)
                if at + length > len(message):
                    return None
                if field == 3:
                    data = bytes(message[at:at + length])
                elif field == 4:
                    form = bytes(message[at:at + length]).decode("utf-8", "replace")
                at += length
            else:
                return None
    except IndexError:
        return None
    return data, form


def _decompress(compression, body, size):
    if compression == "":
        return body
    if compression == "zstd":
        import zstandard
        return zstandard.ZstdDecompressor().decompress(bytes(body), max_output_size=size)
    if compression == "lz4":
        import lz4.frame
        return lz4.frame.decompress(bytes(body))
    raise ValueError(f"unknown chunk compression {compression!r}")


class _Reader:
    def __init__(self):
        self.schemas = {}      # id -> name
        self.video = set()     # channel ids that carry video
        self.frames = []
        self.codec = None
        self.done = False      # the end-of-data record was seen

    def records(self, source, allow_partial):
        """Walks the records in `source`. A record cut off at the end raises _CutOff,
        after the complete records before it have been handled."""
        while source.at < source.end and not self.done:
            op = source.number("B")
            length = source.number("Q")
            if source.at + length > source.end:
                # Messages already written into an uncompressed chunk are still readable.
                if op == CHUNK and allow_partial:
                    self.chunk(_Bytes(source.data, source.at, source.end))
                raise _CutOff
            body = _Bytes(source.data, source.at, source.at + length)
            source.at += length
            if op == SCHEMA:
                number = body.number("H")
                self.schemas[number] = body.text()
            elif op == CHANNEL:
                number, schema = body.number("H"), body.number("H")
                if self.schemas.get(schema) == VIDEO_SCHEMA:
                    self.video.add(number)
            elif op == MESSAGE:
                channel = body.number("H")
                body.number("I")
                log_time = body.number("Q")
                body.number("Q")
                if channel in self.video:
                    fields = _video_fields(body.data[body.at:body.end])
                    if fields and fields[0]:
                        self.frames.append((log_time, fields[0]))
                        if self.codec is None:
                            self.codec = fields[1].lower()
            elif op == CHUNK:
                self.chunk(body)
            elif op == DATA_END:
                self.done = True

    def chunk(self, body):
        body.number("Q")
        body.number("Q")
        size = body.number("Q")
        body.number("I")
        compression = body.text()
        wanted = body.number("Q")
        whole = body.at + wanted <= body.end
        if not whole and compression != "":
            raise _CutOff
        records = _decompress(compression, body.data[body.at:min(body.at + wanted, body.end)], size)
        self.records(_Bytes(records), allow_partial=False)


def extract_frames(path):
    import mmap

    reader = _Reader()
    truncated, error = False, None
    with open(path, "rb") as file:
        if file.seek(0, 2) == 0:
            return [], None, True, None
        with mmap.mmap(file.fileno(), 0, access=mmap.ACCESS_READ) as mapped:
            data = memoryview(mapped)
            try:
                if bytes(data[:len(MAGIC)]) != MAGIC:
                    return [], None, False, "not an MCAP file"
                reader.records(_Bytes(data, len(MAGIC)), allow_partial=True)
                truncated = not reader.done
            except _CutOff:
                truncated = True
            except Exception as problem:  # a damaged record, or a missing decompressor
                error = f"{type(problem).__name__}: {problem}"
            finally:
                data.release()
    return reader.frames, reader.codec, truncated, error
